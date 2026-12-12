//! Bytecode instruction execution.

use super::icons::PIXELS;
use super::predecode::{Instruction, Operands};
use super::proc_refs::PROC_REF;
use super::refcount::counted;
use super::state::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Compiled field declarations and defaults are immutable for the life of a VM.
#[derive(Default)]
pub(crate) struct PlainFieldCache {
    sites: super::field_sites::Procedures,
    rows: std::cell::OnceCell<Vec<std::cell::OnceCell<std::collections::HashSet<u32>>>>,
    recent: std::cell::OnceCell<Box<[std::cell::Cell<Option<FieldDefault>>]>>,
}

#[derive(Clone, Copy)]
struct FieldDefault {
    class: u32,
    field: u32,
    value: Option<Val>,
    ordinary_write: bool,
}

/// Split a `shell()` command into an executable and arguments. dd.exe starts
/// the executable directly, so a missing program returns null instead of a
/// shell's exit status. Quoted executables/arguments stay single tokens.
/// `x % y` and `x %= y`: dd.exe truncates both operands to integers first
/// (5.5 % 2 is 1, -7.5 % 2 is -1).
fn int_mod(x: f32, y: f32) -> Val {
    let (a, b) = (x as i64, y as i64);
    if b == 0 {
        return Val::num(super::pure::DEFAULT_NAN);
    }
    Val::num((a % b) as f32)
}

/// Whether one item passes the atom filter word carried by `IterLoad`.
/// Only live atoms have a runtime class tag; other values match no atom type.
fn atom_filter_accepts(f: &Frame, filter: u32, item: Val) -> bool {
    if item.tag != 0x29 {
        return false;
    }
    let bit = match object_tag(f, item.data) {
        0x08 => 0x1,
        0x09 => 0x2,
        0x0A => 0x20,
        0x0B => 0x100,
        _ => 0,
    };
    filter & bit != 0
}

/// The process `shell(text)` starts. On Windows the command line goes to the
/// program unchanged, as CreateProcess gives it, so backslashes in paths and the
/// program's own quoting rules survive (`cmd /c if exist .\x exit /b 5` works);
/// only the program name (quoted or the first word) is split off to find it.
fn shell_command(text: &str) -> Option<std::process::Command> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let text = text.trim_start();
        let (program, rest) = if let Some(quoted) = text.strip_prefix('"') {
            let end = quoted.find('"')?;
            (&quoted[..end], &quoted[end + 1..])
        } else {
            let end = text.find(char::is_whitespace).unwrap_or(text.len());
            (&text[..end], &text[end..])
        };
        if program.is_empty() {
            return None;
        }
        let mut command = std::process::Command::new(program);
        let rest = rest.trim_start();
        if !rest.is_empty() {
            command.raw_arg(rest);
        }
        Some(command)
    }
    #[cfg(not(windows))]
    {
        let parts = split_shell_command(text);
        let mut command = std::process::Command::new(parts.first()?);
        command.args(&parts[1..]);
        Some(command)
    }
}

/// Pop a call's positional operands in source order. The permissive bytecodes
/// that use this helper supply null for missing leading stack positions.
fn pop_arguments(stack: &mut Vec<Val>, count: usize) -> Vec<Val> {
    if let Some(start) = stack.len().checked_sub(count) {
        return stack.split_off(start);
    }
    let mut args = vec![Val::null(); count - stack.len()];
    args.append(stack);
    args
}

#[cfg(test)]
#[test]
fn positional_arguments_keep_order_and_left_pad_missing_operands() {
    let mut stack = vec![Val::num(1.0), Val::num(2.0), Val::num(3.0)];
    assert_eq!(pop_arguments(&mut stack, 0), []);
    assert_eq!(pop_arguments(&mut stack, 2), [Val::num(2.0), Val::num(3.0)]);
    assert_eq!(pop_arguments(&mut stack, 2), [Val::null(), Val::num(1.0)]);
    assert!(stack.is_empty());
    assert_eq!(pop_arguments(&mut stack, 2), [Val::null(), Val::null()]);
}

/// Take the short positional argument lists emitted by Call directly from the stack.
fn pop_frame_args(stack: &mut Vec<Val>, count: usize) -> CallArgs {
    if count <= 4 && let Some(start) = stack.len().checked_sub(count) {
        let args = CallArgs::from_slice(&stack[start..]);
        stack.truncate(start);
        return args;
    }
    pop_arguments(stack, count).into()
}

/// Only operands that can stay in native temporaries through a nested DM call
/// need a shadow root. Unknown instructions keep the complete stack.
#[inline]
fn callback_operands<'s>(op: u32, operand: Option<&u32>, stack: &'s [Val]) -> &'s [Val] {
    use crate::bytecode::{AM_ARG, AM_CACHE, AM_CACHE_KEY, AM_DOT, AM_GLOBAL, AM_LOCAL, AM_SRC, AM_USR};
    match op {
        // Stack, branch, iterator cursor, literal, and primitive type operations.
        0x00 | 0x0d..=0x17 | 0x19 | 0x1a | 0x21 | 0x23 | 0x36 | 0x4f..=0x51
        | 0x53..=0x55 | 0x60 | 0x84 | 0x85 | 0x9c | 0x9e..=0xa0 | 0x142 | 0x143 | 0x15b | 0x15c => &[],
        // Plain frame/global slots cannot call a user-defined field accessor.
        0x33..=0x35 if matches!(operand, Some(&(AM_ARG | AM_CACHE | AM_CACHE_KEY | AM_DOT
            | AM_GLOBAL | AM_LOCAL | AM_SRC | AM_USR))) => &[],
        0x37..=0x42 | 0x6a if matches!(stack, [.., a, b] if a.tag == 0x2a && b.tag == 0x2a) => &[],
        // CallGlob transfers its argument suffix into the callee's rooted
        // frame. Earlier operands still belong to the suspended caller.
        0x30 => &stack[..stack.len().saturating_sub(operand.copied().unwrap_or(0) as usize)],
        // An explicitly deleted object is src in its Del callback. After that
        // callback its direct references are cleared before the following settle.
        0x0c if stack.last().is_some_and(|v| v.tag == 0x29) => &stack[..stack.len() - 1],
        _ => stack,
    }
}

#[derive(Clone, Copy)]
struct TemporaryArgument { call_pc: usize, after: usize, id: u32, len: usize, proc: usize }

/// Between creation and the external call, permit only pushes of static text.
fn legacy_argument_site(words: &[u32], mut pc: usize) -> Option<(usize, usize)> {
    let mut after = 0;
    while let Some([0x60, tag, _, ..]) = words.get(pc..) {
        if *tag & 255 != 6 { return None; }
        pc += 3;
        after += 1;
    }
    matches!(words.get(pc..), Some([0x116, argc, ..]) if after < *argc as usize).then_some((pc, after))
}

/// Ordinary literal bytes and plain text insertions have no DM callbacks or
/// article/ref side effects. More complex format codes use the interpreter.
fn simple_text_format(pattern: &[u8]) -> Option<usize> {
    let mut count = 0;
    let mut bytes = pattern.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte == 0xff {
            if !matches!(bytes.next(), Some(1 | 2)) { return None; }
            count += 1;
        }
    }
    Some(count)
}

/// Map pixels per tile edge (world.icon_size 32).
const PIXELS_PER_TILE: i32 = 32;

/// A half-open pixel box `[x0, x1) x [y0, y1)`.
#[derive(Clone, Copy)]
pub(crate) struct PixelBox {
    pub(crate) x0: i32,
    pub(crate) y0: i32,
    pub(crate) x1: i32,
    pub(crate) y1: i32,
}

/// A verb attaches to the first interned verbs field, even on a retained deleted id.
fn verb_list(heap: heap::Heap<'_>, object: u32, field: u32, create: impl FnOnce() -> u32) -> u32 {
    if let Some(Val { tag: 0x28, data }) = heap.allocated_get(object, field) {
        return data;
    }
    let id = create();
    heap.allocated_set(object, field, Val { tag: 0x28, data: id });
    id
}

#[cfg(test)]
#[test]
fn frame_reads_observe_realized_args_and_hide_dead_lists() {
    crate::runtime::with_test_vm(|vm| {
        let mut f = vm.standalone_frame(Val::null(), 0);
        let list = f.push_list(vec![]);
        f.locals.push(Val { tag: 0x28, data: list });
        Rc::make_mut(&mut f.args).push(Val::num(11.0));
        let args = f.argument_list();
        f.lists().set_at(args.data, 0, Val::num(19.0));
        assert_eq!(vm.read_var(&f, &Var::Arg(0)), Ok(Val::num(19.0)));
        assert_eq!(vm.read_var(&f, &Var::Local(0)), Ok(Val { tag: 0x28, data: list }));
        f.lists().kill(list);
        assert_eq!(vm.read_var(&f, &Var::Local(0)), Ok(Val::null()));
    });
}

#[cfg(test)]
#[test]
fn addtext_renders_mixed_stack_values_in_order() {
    crate::runtime::with_test_vm(|vm| {
        let mut f = vm.standalone_frame(Val::null(), 0);
        let values = [Val { tag: 6, data: vm.alloc_name("name") }, Val::null(),
            Val::num(42.0), Val { tag: 6, data: vm.alloc_name("dynamic ✓") }];
        let mut stack = values.to_vec();
        let Ok(Outcome::Done(result)) = vm.exec(&[0x6c, 4, 0x12], &mut f, 0, &mut stack, 0) else { panic!("AddText") };
        assert_eq!(vm.string_of(result.data), "name42dynamic ✓");
    });
}

#[cfg(test)]
#[test]
fn temporary_text_is_consumed_before_it_reaches_the_pool() {
    crate::runtime::with_test_vm(|vm| {
        let mut f = vm.standalone_frame(Val::null(), 0);
        let obj = WORLD;
        let raw = vm.ref_text(obj);
        let text = |s: &str| Val { tag: 6, data: vm.alloc_string(s.to_owned()) };
        let cases = [
            (vec![0x148, 0x6d, 0x12], vec![obj], Val::num(raw.len() as f32)),
            (vec![0x148, 0x5b, 0x12], vec![obj], obj),
            (vec![0x148, 0x50, 4, 0x50, 6, 0x6e, 0x12], vec![obj], text(&raw[3..5])),
            (vec![0x148, 0x37, 0x12], vec![text("not the ref"), obj], Val::num(0.0)),
            (vec![0x148, 0x38, 0x12], vec![text("not the ref"), obj], Val::num(1.0)),
            (vec![0x148, 0x3e, 0x12], vec![text("object="), obj], text(&format!("object={raw}"))),
            (vec![0x148, 0x6c, 3, 0x12], vec![text("count"), Val::num(7.0), obj], text(&format!("count7{raw}"))),
        ];
        for (words, mut stack, expected) in cases {
            let Ok(Outcome::Done(value)) = vm.exec(&words, &mut f, 0, &mut stack, 0) else { panic!("generated text expression"); };
            assert_eq!(value, expected);
            assert_eq!(vm.world.dyn_strings.borrow().find(vm.strings, &raw), None);
        }
        let mut stack = vec![obj];
        let Ok(Outcome::Done(escaped)) = vm.exec(&[0x148, 0x12], &mut f, 0, &mut stack, 0) else { panic!("escaping text"); };
        assert_eq!(vm.world.dyn_strings.borrow().find(vm.strings, &raw), Some(escaped.data));
    });
}

#[cfg(test)]
#[test]
fn transient_copytext_fragments_reach_only_the_final_spelling() {
    use crate::bytecode::AM_LOCAL;
    crate::runtime::with_test_vm(|vm| {
        let mut f = vm.standalone_frame(Val::null(), 0);
        let dna = Val { tag: 6, data: vm.alloc_name("TACGAT") };
        let marker = vm.alloc_name("X");
        f.locals = vec![dna, Val::num(3.0)];
        let literal_tag = ((marker >> 16) << 8) | 6;
        let words = [0x6e, 0x60, literal_tag, marker & 0xffff, 0x3e, 0x33, AM_LOCAL, 0,
            0x33, AM_LOCAL, 1, 0x50, 1, 0x3e, 0x60, 0, 0, 0x6e, 0x3e, 0x12];
        let mut stack = vec![dna, Val::num(1.0), Val::num(3.0)];
        let Ok(Outcome::Done(value)) = vm.exec(&words, &mut f, 0, &mut stack, 0) else { panic!("copytext"); };
        assert_eq!(vm.string_of(value.data), "TAXGAT");
        let pool = vm.world.dyn_strings.borrow();
        for fragment in ["TA", "TAX", "GAT"] { assert_eq!(pool.find(vm.strings, fragment), None); }
        assert_eq!(simple_text_format(b"\"\xff\x02\":\xff\x01"), Some(2));
        assert_eq!(simple_text_format(b"\xff\x04"), None);
    });
}

#[cfg(test)]
#[test]
fn numeric_operators_preserve_fractional_values_and_signed_zero() {
    crate::runtime::with_test_vm(|vm| {
        let mut f = vm.standalone_frame(Val::null(), 0);
        for (op, x, y, expected) in [(0x3e, 0.5, 2.25, 2.75_f32), (0x3f, 0.5, 2.25, -1.75), (0x40, -0.0, 2.0, -0.0)] {
            let mut operands = vec![Val::num(x), Val::num(y)];
            let Ok(Outcome::Done(result)) = vm.exec(&[op, 0x12], &mut f, 0, &mut operands, 0) else { panic!("numeric opcode {op}") };
            assert_eq!(result, Val::num(expected));
        }
    });
}

#[cfg(test)]
#[test]
fn builtin_type_matches_path_segments_and_excludes_filters() {
    crate::runtime::with_test_vm(|vm| {
        let f = vm.standalone_frame(Val::null(), 0);
        let object = Val::object(vm.heap().alloc(0, &[]));
        vm.builtin_types.borrow_mut().insert(object.data, BuiltinType { tag: 0x24, path: "/database/query".into() });
        for (path, matched) in [("/data", false), ("/database", true), ("/database/query", true), ("/datum", true)] {
            let expected = Val { tag: 0x24, data: vm.alloc_string(path.into()) };
            assert_eq!(vm.is_object_type(&f, object, expected), matched);
        }
        vm.builtin_types.borrow_mut().get_mut(&object.data).unwrap().path = super::filters::FILTER_PATH.into();
        assert!(!vm.is_object_type(&f, object, Val { tag: 0x20, data: 0 }));
    });
}

#[cfg(test)]
#[test]
fn plain_field_lookup_only_builds_the_requested_class() {
    crate::runtime::with_test_vm(|vm| {
        assert!(vm.is_plain_field(4, vm.alloc_name("name")));
        assert!(!vm.is_plain_field(4, vm.alloc_name("filters")));
        assert!(!vm.is_plain_field(4, vm.alloc_name("not declared")));
        let rows = vm.plain_class_fields.rows.get().unwrap();
        assert_eq!(rows.iter().filter(|row| row.get().is_some()).count(), 1);
    });
}

#[cfg(test)]
#[test]
fn immediate_member_operands_preserve_nested_receiver_and_null_error() {
    use crate::bytecode::{AM_NULL, AM_SET_CACHE, AM_SRC};
    super::state::multi_vm_tests::with_test_vm(|vm| {
        let name = vm.alloc_name("name");
        let child = Val::object(vm.heap().alloc(4, &[(name, Val::num(27.0))]));
        let parent = Val::object(vm.heap().alloc(4, &[(name, child)]));
        let f = vm.standalone_frame(parent, 0);
        assert!(!vm.is_filter_class(child.data, 4));
        let mut pc = 0;
        let words = [AM_SET_CACHE, AM_SET_CACHE, AM_SRC, name, name];
        assert_eq!(vm.read_operand(&f, &words, &mut pc), Ok(Val::num(27.0)));
        assert_eq!((pc, f.cache.get()), (words.len(), child));
        pc = 0;
        assert_eq!(vm.read_operand(&f, &[AM_SET_CACHE, AM_NULL, name], &mut pc),
            Err("Cannot read null.name".to_owned()));
        assert_eq!((pc, f.cache.get()), (3, Val::null()));
    });
}

#[cfg(test)]
#[test]
fn verb_installation_reuses_only_the_first_interned_verbs_id() {
    heap::with_test_heap(|heap, counts| {
        let receiver = heap.alloc(0, &[]);
        heap.tombstone(receiver);
        let alias = Val { tag: 0x28, data: 11 };
        heap.allocated_set(receiver, 24, alias);
        assert_eq!(verb_list(heap, receiver, 23, || 12), 12);
        assert_eq!(heap.allocated_own(receiver, 24), Some(alias));
        assert_eq!(heap.allocated_own(receiver, 23), Some(Val { tag: 0x28, data: 12 }));
        assert_eq!(verb_list(heap, receiver, 23, || panic!("list already installed")), 12);
        assert_eq!(counts.borrow().list(12), 0);
    });
}

impl PixelBox {
    fn overlaps(&self, other: &PixelBox) -> bool {
        self.x0 < other.x1 && other.x0 < self.x1 && self.y0 < other.y1 && other.y0 < self.y1
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn split_shell_command(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;
    for ch in text.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        match ch {
            '\\' if quote != Some('\'') => {
                escaped = true;
                started = true;
            }
            '"' | '\'' => {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                } else {
                    current.push(ch);
                }
                started = true;
            }
            c if c.is_whitespace() && quote.is_none() => {
                if started {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if escaped {
        current.push('\\');
    }
    if started {
        out.push(current);
    }
    out
}

std::thread_local! {
    /// Inclusive wall time per DM proc, enabled by `RUSTYOND_PROFILE`.
    static PROC_PROFILE: RefCell<HashMap<usize, (u64, f64)>> = RefCell::new(HashMap::new());
    /// Direct (non-child-call) time per proc. Inclusive timings make every
    /// caller of `grant_language` look hot; this names the leaf that is slow.
    static PROC_SELF: RefCell<HashMap<usize, (u64, f64)>> = RefCell::new(HashMap::new());
    /// Microseconds spent in child proc calls, one frame per currently-executing proc.
    static PROF_CHILD_TIME: RefCell<Vec<f64>> = RefCell::new(Vec::new());
    /// Inclusive wall time for top-level "actions": root proc calls from the scheduler.
    static ROOT_PROFILE: RefCell<HashMap<usize, (u64, f64)>> = RefCell::new(HashMap::new());
    static OPCODE_PROFILE: RefCell<HashMap<u32, (u64, f64)>> = RefCell::new(HashMap::new());
    static TARGET_OP_PROFILE: RefCell<HashMap<(usize, u32), (u64, f64)>> = RefCell::new(HashMap::new());
}

/// Records wall time for one bytecode instruction. The `Drop` guard is needed
/// because most match arms return or `continue` before the end of the loop.
struct OpTimer {
    op: u32,
    target: Option<usize>,
    started: Option<std::time::Instant>,
}

impl Drop for OpTimer {
    fn drop(&mut self) {
        if let Some(started) = self.started {
            let us = started.elapsed().as_secs_f64() * 1_000_000.0;
            if let Some(target) = self.target {
                TARGET_OP_PROFILE.with(|profile| {
                    let mut profile = profile.borrow_mut();
                    let entry = profile.entry((target, self.op)).or_insert((0, 0.0));
                    entry.0 += 1;
                    entry.1 += us;
                });
            } else {
                OPCODE_PROFILE.with(|profile| {
                    let mut profile = profile.borrow_mut();
                    let entry = profile.entry(self.op).or_insert((0, 0.0));
                    entry.0 += 1;
                    entry.1 += us;
                });
            }
        }
    }
}

fn percent(part: f64, total: f64) -> f64 {
    if total > 0.0 { part / total * 100.0 } else { 0.0 }
}

fn capture_game_proc(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    (path.contains("/fnf_game_over/") && matches!(name,
        "New" | "show_buttons" | "add_screen" | "show_body" | "hide_body" |
        "pop_in" | "retry" | "give_up"))
        || (path.contains("/fullscreen/fnf/button/") && name == "pop_in")
        || (path.contains("/weird_route/") && matches!(name,
            "New" | "prepare" | "put" | "hold" | "make_screen" | "play_scene"))
        || matches!(name, "weird_route_build_factory" | "weird_route_build_lake")
        || (path.contains("/fnf_battle/") && matches!(name, "start" | "begin_countdown" | "begin_song"))
        || (path.contains("/fnf_hud/") && matches!(name, "Initialize" | "Destroy"))
        || path == "/datum/controller/subsystem/garbage/proc/HandleQueue"
}

impl<'a> Vm<'a> {
    fn capture_src(&self, frame: &Frame, returned: Option<Val>) -> serde_json::Value {
        use serde_json::{Map, json};

        let owner = frame.src;
        let field = |object, name| self.field_by_name(object, name);
        let player = field(owner, "player");
        let singer = field(owner, "singer");
        let hud_mob = field(owner, "hud_owner").and_then(|hud| field(hud, "mymob"));
        let client = [Some(owner), player, singer, hud_mob, Some(frame.usr)].into_iter().flatten()
            .find_map(|object| field(object, "client").filter(|client| client.tag == 0x29));
        let screen = client.and_then(|object| field(object, "screen")).filter(|v| v.tag == 0x28);
        let describe = |value: Val| {
            if value.tag != 0x29 {
                return json!({"tag": value.tag, "data": value.data,
                    "number": (value.tag == 0x2a).then(|| value.as_f32())});
            }
            let exists = self.heap().exists(value.data);
            let mut appearance = Map::new();
            for name in ["alpha", "color", "plane", "layer", "screen_loc"] {
                if let Some(v) = field(value, name) {
                    appearance.insert(name.to_owned(), json!(self.render_val(&v).chars().take(160).collect::<String>()));
                }
            }
            let (vis_list, locs) = {
                let contents = self.world.contents.borrow();
                (contents.vis.contents_list(value.data), contents.vis.locs_list(value.data))
            };
            let related_ids = |list: Option<u32>| list.map(|id| (1..=self.lists().len(id).min(12))
                .map(|index| self.lists().index_get(id, Val::num(index as f32)).data)
                .collect::<Vec<_>>());
            let object_id = |value: Val| (value.tag == 0x29).then_some(value.data);
            json!({"id": value.data, "exists": exists,
                "in_screen": screen.map(|list| self.lists().contains(list.data, value)),
                "appearance": appearance,
                "vis_contents_len": vis_list.map(|id| self.lists().len(id)),
                "vis_contents": related_ids(vis_list), "vis_locs": related_ids(locs),
                "loc": field(value, "loc").and_then(object_id),
                "rig": field(value, "limb_rig").and_then(object_id),
                "hud": field(value, "hud_used").and_then(object_id)})
        };
        let mut observed = Map::new();
        for name in ["retrying", "can_retry", "showing_body", "retry_button", "give_up_button",
            "blackout", "figure", "singer", "player", "moffer", "left", "right", "npc", "healthbar",
            "left_portrait", "right_portrait", "hud_owner", "came_from", "factory", "lake", "origin"] {
            if let Some(value) = field(owner, name) {
                observed.insert(name.to_owned(), describe(value));
            }
        }
        let args: Vec<_> = frame.args.iter().take(4).filter(|value| value.tag == 0x29)
            .copied().map(describe).collect();
        json!({"src": describe(owner), "fields": observed, "object_args": args,
            "returned": returned.filter(|value| value.tag == 0x29).map(describe),
            "client": client.map(|value| value.data),
            "screen_len": screen.map(|list| self.lists().len(list.data))})
    }

    fn text_operand(&self, text: String, words: &[u32], pc: usize, enabled: bool, f: &Frame,
        pending: &mut Option<TemporaryArgument>) -> Val {
        if enabled && text.len() >= 128 && self.exec.text_dispatch.get() == super::refcount::TextDispatch::TickCollector {
            let site = legacy_argument_site(words, pc).or_else(|| {
                // file_append(json + LF, "[directory]/filename") leaves the
                // first operand on the stack while formatting a scalar path.
                let [0x33, crate::bytecode::AM_GLOBAL, global, 0x02, pattern, 1, 0x116, 2, ..] = words.get(pc..)? else { return None };
                let value = *f.world.globals.borrow().get(*global as usize)?;
                (value.tag == 6 && simple_text_format(self.string_raw.get(*pattern as usize)?) == Some(1))
                    .then_some((pc + 6, 1))
            });
            if let Some((call_pc, after)) = site {
                let len = text.len();
                let (id, fresh) = self.new_text_argument(text);
                if fresh { *pending = Some(TemporaryArgument { call_pc, after, id, len, proc: self.exec.current_proc() }); }
                return Val { tag: 6, data: id };
            }
        }
        Val { tag: 6, data: self.alloc_string(text) }
    }

    fn can_consume_winset_text(&self, stack: &[Val]) -> bool {
        let [.., player, control] = stack else { return false };
        let dispatch = self.exec.text_dispatch.get();
        let safe_boundary = dispatch == super::refcount::TextDispatch::TickCollector
            || dispatch == super::refcount::TextDispatch::Ready && !stack.iter().copied().any(counted::tracked);
        safe_boundary && matches!(player.tag, 0 | 0x0e | 0x29) && (control.tag == 0
            || control.tag == 6 && (control.data as usize) < self.strings.len() + self.world.dyn_strings.borrow().len())
    }

    /// The queue takes ownership of a completed string. A target, control
    /// or pending finalizer that could see intermediate IDs keeps dispatch.
    fn finish_generated_text(&self, text: String, words: &[u32], pc: &mut usize, budget: &mut u64,
        fuse: bool, f: &Frame, stack: &mut Vec<Val>, temporary: &mut Option<TemporaryArgument>) {
        if fuse && words.get(*pc) == Some(&0x10c) && *budget % 16384 != 16383 && self.can_consume_winset_text(stack) {
            let control = stack.pop().unwrap();
            let player = stack.pop().unwrap();
            self.queue_winset(player, control, || text);
            #[cfg(feature = "vm-counters")]
            crate::vm_counters::instruction(0x10c);
            *pc += 1;
            *budget += 1;
        } else {
            stack.push(self.text_operand(text, words, *pc, fuse, f, temporary));
        }
    }

    /// Interpolated text, concatenation and ref() often feed an immediate consumer.
    /// These instructions cannot publish their temporary operand. Compare using
    /// the canonical ID to preserve DMB duplicates and distinct raw-byte twins.
    fn push_generated_text(&self, text: String, words: &[u32], pc: &mut usize, budget: &mut u64,
        pair: bool, f: &mut Frame, stack: &mut Vec<Val>, temporary: &mut Option<TemporaryArgument>) {
        // A pending small-world release can call Del at the next dispatch boundary.
        let tail = if pair && self.exec.text_dispatch.get() != super::refcount::TextDispatch::Pending
            && !self.debug.len && *budget % 16384 < 16381 {
            words.get(*pc..).unwrap_or_default()
        } else { &[][..] };
        // Format without interning its text operand. A ternary often jumps
        // directly from json_encode(value) to the enclosing interpolation.
        let (format, jump) = match tail {
            [0x0f, target, ..] if (*target as usize) > *pc => (words.get(*target as usize..).unwrap_or_default(), true),
            _ => (tail, false),
        };
        if let [0x02, pattern, argc, ..] = format && *argc != 0 && (*argc as usize - 1) <= stack.len()
            && let Some(pattern) = self.string_raw.get(*pattern as usize)
            && let Some(count) = simple_text_format(pattern) && count == *argc as usize
            && stack[stack.len() - (count - 1)..].iter().all(|v| v.tag == 6
                && (v.data as usize) < self.strings.len() + self.world.dyn_strings.borrow().len())
            && (format.get(3) != Some(&0x10c) || self.can_consume_winset_text(&stack[..stack.len() - (count - 1)]))
        {
            const RAW: Val = Val { tag: 0xfe, data: 0 };
            stack.push(RAW);
            let first = stack.len() - count;
            let out = dm_format_str(pattern, &stack[first..], |v, _, _| {
                if v == RAW { std::borrow::Cow::Borrowed(text.as_str()) } else { self.string_text(v.data) }
            }, |_| unreachable!(), |_| None);
            stack.truncate(first);
            if jump { *pc = tail[1] as usize; *budget += 1; }
            #[cfg(feature = "vm-counters")]
            { if jump { crate::vm_counters::instruction(0x0f); } crate::vm_counters::instruction(0x02); }
            *pc += 3;
            *budget += 1;
            self.finish_generated_text(out, words, pc, budget, true, f, stack, temporary);
            return;
        }
        // copytext(a, ...) + literal + copytext(b, n + 1) occurs in DM's
        // random sequence mutation. All intervening reads are frame slots.
        if let [0x60, tag, _, 0x3e, 0x33, crate::bytecode::AM_LOCAL, _, 0x33, crate::bytecode::AM_LOCAL, _,
                0x50, 1, 0x3e, 0x60, 0, 0, 0x6e, 0x3e, ..] = tail
            && *tag & 255 == 6 && *budget % 16384 < 16373
            && let Some((source, _)) = self.frame_operand(f, words, *pc + 5) && source.tag == 6
            && let Some((index, _)) = self.frame_operand(f, words, *pc + 8) && index.tag == 0x2a
        {
            let mut pos = *pc + 1;
            let literal = decode_value_val(words, &mut pos);
            let mut joined = text;
            self.append_text_value(&mut joined, literal);
            let full = self.string_of(source.data);
            let span = full.len() as i64;
            let start = (index.as_f32() + 1.0) as i64;
            let begin = if start < 0 { (span + start).max(0) } else { start.saturating_sub(1).clamp(0, span) };
            joined.push_str(&String::from_utf8_lossy(&full.as_bytes()[begin as usize..]));
            #[cfg(feature = "vm-counters")]
            for op in [0x60, 0x3e, 0x33, 0x33, 0x50, 0x3e, 0x60, 0x6e, 0x3e] { crate::vm_counters::instruction(op); }
            *pc += 18;
            *budget += 9;
            stack.push(Val { tag: 6, data: self.alloc_string(joined) });
            return;
        }
        let value = match tail {
            [op @ (0x6d | 0x14d), ..] if *op == 0x14d || !text.contains('\u{fffd}') => {
                Val::num(if *op == 0x14d { text.chars().count() } else { text.len() } as f32)
            }
            [0x5b, ..] if super::textref::parse_text_ref(&text).is_some_and(|(ty, _, _)| ty != 6) => {
                self.locate_text(f, stack, &text, Val::null())
            }
            [op @ (0x37 | 0x38), ..] if stack.last().is_none_or(|v| v.tag != 6
                || (v.data as usize) < self.strings.len() + self.world.dyn_strings.borrow().len()) => {
                let other = stack.pop().unwrap_or_else(Val::null);
                let equal = other.tag == 6 && {
                    let mut pool = self.world.dyn_strings.borrow_mut();
                    pool.load_dmb(self.strings);
                    pool.find(self.strings, &text) == Some(other.data)
                        && self.string_raw.get(other.data as usize).is_none_or(|raw| text_bytes_match(raw, &text))
                };
                f.flag = equal == (*op == 0x37);
                Val::num(u8::from(f.flag) as f32)
            }
            [0x60, tag, _, 0x3e, ..] if *tag & 255 == 6 => {
                let mut pos = *pc + 1;
                let suffix = decode_value_val(words, &mut pos);
                let mut joined = text;
                self.append_text_value(&mut joined, suffix);
                #[cfg(feature = "vm-counters")]
                { crate::vm_counters::instruction(0x60); crate::vm_counters::instruction(0x3e); }
                *pc += 4;
                *budget += 2;
                stack.push(self.text_operand(joined, words, *pc, true, f, temporary));
                return;
            }
            [0x3e, ..] if stack.last().is_some_and(|left| left.tag == 6
                && (left.data as usize) < self.strings.len() + self.world.dyn_strings.borrow().len()) => {
                let left = stack.pop().unwrap();
                let mut joined = self.string_of(left.data);
                joined.push_str(&text);
                Val { tag: 6, data: self.alloc_string(joined) }
            }
            [0x6c, argc, ..] if *argc != 0 && (*argc as usize - 1) <= stack.len()
                && stack[stack.len() - (*argc as usize - 1)..].iter().all(|v| matches!(v.tag, 0 | 0x2a)
                    || v.tag == 6 && (v.data as usize) < self.strings.len() + self.world.dyn_strings.borrow().len()) => {
                let mut joined = String::new();
                for left in stack.drain(stack.len() - (*argc as usize - 1)..) {
                    self.append_text_value(&mut joined, left);
                }
                joined.push_str(&text);
                #[cfg(feature = "vm-counters")]
                crate::vm_counters::instruction(0x6c);
                *pc += 2;
                *budget += 1;
                stack.push(Val { tag: 6, data: self.alloc_string(joined) });
                return;
            }
            [0x50, from, 0x50, to, copy @ (0x6e | 0x14e), ..] if text.is_ascii() => {
                // PushInt goes through f32 even when the literal does not fit exactly.
                let len = text.len() as i64;
                let position = |value: u32| {
                    let value = (value as i32 as f32) as i64;
                    if value < 0 { (len + value).max(0) } else { (value - 1).clamp(0, len) }
                };
                let start = position(*from) as usize;
                let end = if *to == 0 { text.len() } else { position(*to) as usize }.max(start);
                let value = Val { tag: 6, data: self.alloc_string(text[start..end].to_owned()) };
                #[cfg(feature = "vm-counters")]
                for instruction in [0x50, 0x50, *copy] { crate::vm_counters::instruction(instruction); }
                let _ = copy;
                *pc += 5;
                *budget += 3;
                stack.push(value);
                return;
            }
            _ => {
                self.finish_generated_text(text, words, pc, budget, !tail.is_empty(), f, stack, temporary);
                return;
            }
        };
        #[cfg(feature = "vm-counters")]
        crate::vm_counters::instruction(words[*pc]);
        *budget += 1;
        *pc += 1;
        stack.push(value);
    }

    /// Run `words` from `pc`, landing runtime errors on this frame's open `try` blocks.
    pub(crate) fn exec(&self, words: &[u32], f: &mut Frame, depth: usize, stack: &mut Vec<Val>, pc: usize) -> Result<Outcome, String> {
        self.exec_slice(words, f, depth, stack, pc, false)
    }

    pub(crate) fn exec_slice(&self, words: &[u32], f: &mut Frame, depth: usize, stack: &mut Vec<Val>, mut pc: usize, resumed: bool) -> Result<Outcome, String> {
        let _region = self.world.region_profile.as_ref().and_then(|p| p.enter(self, f, self.exec.cur_proc.get()));
        #[cfg(feature = "level-check")]
        if resumed && let Some(check) = self.world.region_profile.as_ref().and_then(|p| p.checker.as_ref()) {
            check.resume_or_error("resumed_continuation");
        }
        self.world.dm_profile.enter(f, self.world.tick_started.get(), self.world.tick_lag.get());
        self.exec.open_tries.set(self.exec.open_tries.get() + f.tries.len());
        let profile_proc = self.exec.cur_proc.get();
        let native_start = (self.native_sample_proc == Some(profile_proc)).then(|| {
            (std::time::SystemTime::now(), std::time::Instant::now())
        });
        let profile_root = self.exec.call_stack.borrow().len() == 1;
        let capture = crate::profiler::active();
        let capture_root = capture && self.exec.call_stack.borrow().len() == 1;
        if capture_root {
            crate::profiler::dm_root();
        }
        let trace_path = if capture && crate::profiler::trace_enabled() {
            self.proc_paths.get(profile_proc).filter(|path| capture_game_proc(path))
        } else {
            None
        };
        let trace = trace_path.map(|path| crate::profiler::trace_start(
            path, resumed, self.world.time.get(), self.capture_src(f, None),
        ));
        let started = self.debug.profile.then(std::time::Instant::now);
        if started.is_some() {
            PROF_CHILD_TIME.with(|s| s.borrow_mut().push(0.0));
        }
        let decoded = self.predecode.instructions(self, f.proc_index, words);
        let _del_scope = self.exec.enter_hard_delete_scope();
        let mut del_epoch = self.exec.hard_delete_epoch.get();
        loop {
            // Once the world switches collectors it never goes back. Specializing
            // here removes the caller-operand guard from its instruction loop.
            let tick = self.exec.text_dispatch.get() == super::refcount::TextDispatch::TickCollector;
            let out = match (decoded, tick) {
                (Some(code), true) => self.exec_body::<true, true>(words, f, depth, stack, pc, capture, code, &mut del_epoch),
                (None, true) => self.exec_body::<false, true>(words, f, depth, stack, pc, capture, &[], &mut del_epoch),
                (Some(code), false) => self.exec_body::<true, false>(words, f, depth, stack, pc, capture, code, &mut del_epoch),
                (None, false) => self.exec_body::<false, false>(words, f, depth, stack, pc, capture, &[], &mut del_epoch),
            };
            // Byondapi's extra return after an await is not an error: no origin, no catch.
            let extra = matches!(&out, Err(e) if super::byondapi::is_extra_return(e));
            if let Err(e) = &out
                && !extra
            {
                #[cfg(feature = "level-check")]
                if let Some(check) = self.world.region_profile.as_ref().and_then(|p| p.checker.as_ref()) {
                    check.resume_or_error("runtime_error");
                }
                if capture {
                    crate::profiler::error();
                }
                if !f.error_reported {
                    self.capture_error_origin(f, e);
                }
            }
            let other = match out {
                Err(e) if !f.tries.is_empty() && !extra => {
                    if self.exec.hard_delete_epoch.get() != del_epoch
                        && self.scrub_frame_after_hard_delete(f, stack, &mut del_epoch)
                    {
                        Ok(Outcome::Done(Val::null()))
                    } else {
                        self.exec.open_tries.set(self.exec.open_tries.get() - 1);
                        pc = self.enter_catch(f, stack, &e);
                        continue;
                    }
                }
                other => other,
            };
            self.exec.open_tries.set(self.exec.open_tries.get() - f.tries.len());
            self.world.dm_profile.leave(
                f,
                matches!(&other, Ok(Outcome::Yielded)),
                self.world.tick_started.get(),
                self.world.tick_lag.get(),
            );
            if let Some(started) = started {
                let us = started.elapsed().as_secs_f64() * 1_000_000.0;
                let child_us = PROF_CHILD_TIME.with(|s| {
                    let mut stack = s.borrow_mut();
                    let child = stack.pop().unwrap_or(0.0);
                    if let Some(parent) = stack.last_mut() {
                        *parent += us;
                    }
                    child
                });
                if self.debug.profile {
                    PROC_PROFILE.with(|profile| {
                        let mut profile = profile.borrow_mut();
                        let entry = profile.entry(profile_proc).or_insert((0, 0.0));
                        entry.0 += 1;
                        entry.1 += us;
                    });
                    PROC_SELF.with(|profile| {
                        let mut profile = profile.borrow_mut();
                        let entry = profile.entry(profile_proc).or_insert((0, 0.0));
                        entry.0 += 1;
                        entry.1 += (us - child_us).max(0.0);
                    });
                    if profile_root {
                        ROOT_PROFILE.with(|profile| {
                            let mut profile = profile.borrow_mut();
                            let entry = profile.entry(profile_proc).or_insert((0, 0.0));
                            entry.0 += 1;
                            entry.1 += us;
                        });
                    }
                }
            }
            if capture {
                crate::profiler::checkpoint_return(&self.exec.call_stack, capture_root);
                if capture_root {
                    crate::profiler::dm_root_end();
                }
            }
            if let Some((path, trace)) = trace_path.zip(trace) {
                let kind = match &other {
                    Ok(Outcome::Done(_)) => "return",
                    Ok(Outcome::Yielded) => "yield",
                    Err(_) if extra => "await return",
                    Err(_) => "error",
                };
                let returned = match &other {
                    Ok(Outcome::Done(value)) => Some(*value),
                    _ => None,
                };
                crate::profiler::trace_end(trace, kind, path, self.world.time.get(), self.capture_src(f, returned));
            }
            if let Some((utc, timer)) = native_start {
                let elapsed = timer.elapsed().as_micros();
                let start = utc.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_micros();
                let kind = match &other {
                    Ok(Outcome::Done(v)) if v.tag == 0x29 => "object",
                    Ok(Outcome::Done(_)) => "return",
                    Ok(Outcome::Yielded) => "yield",
                    Err(_) => "error",
                };
                eprintln!("[native-sample] proc={profile_proc} start_us={start} duration_us={elapsed} outcome={kind}");
            }
            return other;
        }
    }

    /// With `RUSTYOND_PROFILE` set, print the profile every
    /// `RUSTYOND_PROFILE_EVERY` seconds (default 30) while the VM runs, so a slow
    /// or stalled run can be read as it happens rather than after it ends.
    pub(crate) fn maybe_dump_proc_profile(&self) {
        if !self.debug.profile {
            return;
        }
        thread_local! {
            static LAST: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
        }
        let every = std::env::var("RUSTYOND_PROFILE_EVERY").ok().and_then(|v| v.parse().ok()).unwrap_or(30u64);
        let now = std::time::Instant::now();
        let due = LAST.with(|last| match last.get() {
            None => {
                last.set(Some(now));
                false
            }
            Some(t) if now.duration_since(t).as_secs() >= every => {
                last.set(Some(now));
                true
            }
            Some(_) => false,
        });
        if due {
            eprintln!("[prof] --- last {every} s, tick {} ---", self.now.get());
            self.dump_proc_profile();
        }
    }

    /// Print and clear the timings collected since the last call. Percentages are of
    /// the measured total for that table; `[proaction]` is the root-proc view, i.e.
    /// the scheduler-level action a child proc's exclusive time rolled up into.
    pub(crate) fn dump_proc_profile(&self) {
        if !self.debug.profile { return; }
        let mut rows: Vec<(usize, u64, f64)> = PROC_PROFILE.with(|profile| {
            profile.borrow_mut().drain()
                .map(|(proc, (calls, us))| (proc, calls, us))
                .collect()
        });
        let inclusive_total: f64 = rows.iter().map(|row| row.2).sum();
        rows.sort_by(|a, b| b.2.total_cmp(&a.2));
        let mut self_rows: Vec<(usize, u64, f64)> = PROC_SELF.with(|profile| {
            profile.borrow_mut().drain()
                .map(|(proc, (calls, us))| (proc, calls, us))
                .collect()
        });
        let self_total: f64 = self_rows.iter().map(|row| row.2).sum();
        self_rows.sort_by(|a, b| b.2.total_cmp(&a.2));
        let mut op_rows: Vec<(u32, u64, f64)> = OPCODE_PROFILE.with(|profile| {
            profile.borrow_mut().drain()
                .map(|(op, (calls, us))| (op, calls, us))
                .collect()
        });
        let op_total: f64 = op_rows.iter().map(|row| row.2).sum();
        op_rows.sort_by(|a, b| b.2.total_cmp(&a.2));
        let mut root_rows: Vec<(usize, u64, f64)> = ROOT_PROFILE.with(|profile| {
            profile.borrow_mut().drain()
                .map(|(proc, (calls, us))| (proc, calls, us))
                .collect()
        });
        let root_total: f64 = root_rows.iter().map(|row| row.2).sum();
        root_rows.sort_by(|a, b| b.2.total_cmp(&a.2));

        let label = |proc: usize| -> &str {
            self.proc_paths.get(proc).map(String::as_str).filter(|path| !path.is_empty())
                .unwrap_or("<spawned-or-unknown>")
        };
        eprintln!(
            "[proftotal] inclusive={inclusive_total:.0}us self={self_total:.0}us opcode={op_total:.0}us root={root_total:.0}us"
        );
        for (proc, calls, us) in rows.into_iter().take(20) {
            let path = label(proc);
            eprintln!("[prof] {us:>10.0}us {:>6.2}% calls={calls:<7} {path}", percent(us, inclusive_total));
        }
        for (proc, calls, us) in self_rows.into_iter().take(20) {
            let path = label(proc);
            eprintln!("[proself] {us:>10.0}us {:>6.2}% calls={calls:<7} {path}", percent(us, self_total));
        }
        for (op, calls, us) in op_rows.into_iter().take(12) {
            eprintln!("[profop] {us:>10.0}us {:>6.2}% calls={calls:<7} op=0x{op:04x}", percent(us, op_total));
        }
        for (proc, calls, us) in root_rows.into_iter().take(20) {
            let path = label(proc);
            eprintln!("[proaction] {us:>10.0}us {:>6.2}% calls={calls:<7} {path}", percent(us, root_total));
        }
        let mut target_rows: Vec<(usize, u32, u64, f64)> = TARGET_OP_PROFILE.with(|profile| {
            profile.borrow_mut().drain()
                .map(|((proc, op), (calls, us))| (proc, op, calls, us))
                .collect()
        });
        target_rows.sort_by(|a, b| b.3.total_cmp(&a.3));
        for (proc, op, calls, us) in target_rows.into_iter().take(20) {
            let path = label(proc);
            eprintln!("[proftarget] {us:>10.0}us calls={calls:<7} op=0x{op:04x} {path}");
        }
    }

    /// Pop the innermost open `try`, reset the operand stack and push the caught value:
    /// the thrown value for `throw`, else a new /exception named by the error text.
    /// Returns the catch block's pc. Callers keep `open_tries` in step.
    pub(crate) fn enter_catch(&self, f: &mut Frame, stack: &mut Vec<Val>, error: &str) -> usize {
        let t = f.tries.pop().expect("enter_catch needs an open try");
        stack.truncate(t.depth);
        let origin = self.take_error_origin(f, error);
        let thrown = self.exec.pending_throw.take();
        if let Some(value) = thrown {
            // The catch stack takes over this root; the candidate is deferred by
            // `root_holds` while the value is on the stack.
            counted::candidate(&f.world.ref_counts, value);
        }
        let value = thrown.unwrap_or_else(|| self.new_exception(f, &origin));
        stack.push(value);
        t.catch_pc
    }

    pub(crate) fn new_exception(&self, f: &Frame, origin: &super::errors::ErrorOrigin) -> Val {
        let name = self.alloc_string(origin.message.clone());
        let Some(cls) = self.class_paths.iter().position(|p| p == "/exception") else {
            return Val { tag: 0x06, data: name };
        };
        let mut fields = Vec::with_capacity(4);
        fields.push((self.alloc_name("name"), Val { tag: 0x06, data: name }));
        let desc = self.alloc_string(origin.desc.clone());
        fields.push((self.alloc_name("desc"), Val { tag: 0x06, data: desc }));
        if let Some(file) = &origin.file {
            let file = self.alloc_string(file.clone());
            fields.push((self.alloc_name("file"), Val { tag: 0x06, data: file }));
            fields.push((self.alloc_name("line"), Val::num(origin.line as f32)));
        }
        Val::object(f.heap().alloc(cls as u32, &fields))
    }

    /// Leave every open `try` whose body does not contain `dest` (`Catch`, `TryJmp`).
    fn leave_tries(&self, f: &mut Frame, dest: usize) {
        while let Some(t) = f.tries.last() {
            if dest >= t.start && dest < t.catch_pc {
                break;
            }
            f.tries.pop();
            self.exec.open_tries.set(self.exec.open_tries.get() - 1);
        }
    }

    pub(super) fn class_by_path(&self, path: &str) -> Option<usize> {
        self.class_index.get_or_init(|| {
            let mut index = std::collections::HashMap::with_capacity(self.class_paths.len());
            for (id, name) in self.class_paths.iter().enumerate() {
                index.entry(name.as_str()).or_insert(id);
            }
            index
        }).get(path).copied()
    }

    /// BYOND's text-to-type lookup (`text2path`, `call("/proc/p")`): a class path, or a
    /// proc or verb declared at exactly that path (`/T/proc/p`, `/T/verb/v`, `/proc/p`).
    /// An override written `/T/p` or an inherited `/Sub/proc/p` is no path of its own.
    pub(crate) fn text_to_path(&self, text: &str) -> Val {
        if let Some(i) = self.class_by_path(text) {
            return Val { tag: self.world.class_tags[i], data: i as u32 };
        }
        let declared = text.contains("/proc/") || text.contains("/verb/");
        match self.proc_index.get(text) {
            Some(&i) if declared && self.proc_paths.get(i).is_some_and(|p| p == text) => Val { tag: 0x26, data: i as u32 },
            _ => Val::null(),
        }
    }

    /// istype(v, ty) for a type value `ty`.
    pub(crate) fn istype_value(&self, f: &Frame, v: Val, ty: Val) -> bool {
        if ty.tag == 0x59 {
            // /vector, /alist, /callee, and /pixloc share tag 0x59; the class path says which.
            return match self.class_paths.get(ty.data as usize).map(String::as_str) {
                Some("/alist") => v.tag == 0x28 && f.lists().is_alist(v.data),
                Some("/vector") => v.tag == VEC_TAG,
                Some("/callee") => v.tag == PROC_REF,
                Some("/pixloc") => v.tag == PIXLOC_TAG,
                _ => false,
            };
        } else if ty.tag == 0x28 {
            // `/list` type, as pushed for istype(x, /list) and for the implicit
            // form istype(L) on a `var/list/L`. Only list values match, as in
            // islist() and IsList; dd.exe 516.1667 gives 0 for text and null, and
            // for an alist.
            v.tag == 0x28 && !f.lists().is_alist(v.data)
        } else if matches!(ty.tag, 0x08..=0x0b | 0x20 | 0x24 | 0x3b | 0x3F) {
            self.is_object_type(f, v, ty)
        } else if let Some(matched) = self.istype_instance_or_appearance(f, v, ty) {
            matched
        } else {
            false
        }
    }

    /// round(), ceil(), trunc() and fract(): numbers (null and other values as 0) and
    /// each component of a vector.
    fn map_components(&self, v: Val, op: fn(f32) -> f32) -> Val {
        if v.tag == PIXLOC_TAG {
            let p = self.world.pixlocs.borrow().get(v.data as usize).copied();
            if let Some(p) = p {
                let next = Pixloc { x: op(p.x), y: op(p.y), z: p.z };
                let mut pix = self.world.pixlocs.borrow_mut();
                let idx = pix.len() as u32;
                pix.push(next);
                return Val { tag: PIXLOC_TAG, data: idx };
            }
            return Val::null();
        }
        if let Some(vec) = vector_of(self, v) {
            return push_vector(self, vec.dim, [op(vec.x), op(vec.y), op(vec.z)]);
        }
        let x = if v.tag == 0x06 { 0.0 } else { v.as_f32() };
        Val::num(op(x))
    }

    fn make_pixloc(&self, f: &Frame, args: &[Val]) -> Result<Val, String> {
        let tw = f32::from(f.world.tile_w).max(1.0);
        let th = f32::from(f.world.tile_h).max(1.0);
        let num = |i: usize| args.get(i).filter(|v| v.tag == 0x2A).map_or(0.0, |v| v.as_f32());
        let first = args.first().copied().unwrap_or_else(Val::null);
        let p = match first.tag {
            0x29 => {
                let Some(turf) = atom_turf(f, first.data) else { return Ok(Val::null()) };
                let Some((tx, ty, tz)) = f.world.grid.borrow().positions.coords(turf) else { return Ok(Val::null()) };
                let kind = object_tag(f, first.data);
                let (base_sx, base_sy) = if matches!(kind, 0x08 | 0x09) {
                    let sx = if f.world.step_x_id != 0xFFFF {
                        f.heap().get(first.data, f.world.step_x_id).filter(|v| v.tag == 0x2A).map_or(0.0, |v| v.as_f32())
                    } else { 0.0 };
                    let sy = if f.world.step_y_id != 0xFFFF {
                        f.heap().get(first.data, f.world.step_y_id).filter(|v| v.tag == 0x2A).map_or(0.0, |v| v.as_f32())
                    } else { 0.0 };
                    (sx, sy)
                } else { (0.0, 0.0) };
                Pixloc {
                    x: (tx - 1) as f32 * tw + 1.0 + base_sx + num(1),
                    y: (ty - 1) as f32 * th + 1.0 + base_sy + num(2),
                    z: tz,
                }
            }
            PIXLOC_TAG => {
                let Some(base) = f.world.pixlocs.borrow().get(first.data as usize).copied() else { return Ok(Val::null()) };
                Pixloc { x: base.x + num(1), y: base.y + num(2), z: base.z }
            }
            0x2A => {
                let z = args.get(2).filter(|v| v.tag == 0x2A).map_or(1, |v| v.as_f32() as i32);
                let maxz = f.world.grid.borrow().dimensions.2 as i32;
                if z < 1 || z > maxz {
                    return Err(format!("z={z} is out of bounds in pixloc()"));
                }
                Pixloc { x: first.as_f32(), y: num(1), z }
            }
            _ => return Ok(Val::null()),
        };
        let mut pix = f.world.pixlocs.borrow_mut();
        let idx = pix.len() as u32;
        pix.push(p);
        Ok(Val { tag: PIXLOC_TAG, data: idx })
    }

    /// `x ** 2` / `x ** -1`, compiled as their own opcodes: a datum's operator**(exp),
    /// `None` for numbers and null, else `type mismatch`.
    fn pow_operand(&self, f: &Frame, v: Val, exp: f32, depth: usize) -> Result<Option<Val>, String> {
        if matches!(v.tag, 0x2A | 0x00) {
            return Ok(None);
        }
        if let Some(r) = self.call_operator(f, v, "**", Val::num(exp), depth)? {
            return Ok(Some(r));
        }
        Err(format!("type mismatch: {} ** {exp}", self.operand_text(f, v)))
    }

    /// Vector arithmetic: `+`/`-` of two vectors, `*`/`/` by a number or another vector
    /// (piecewise; a 0 numerator gives 0). The dimension is the larger one. `None` when
    /// the operands are not one of these forms.
    pub(crate) fn vector_arith(&self, symbol: &str, a: Val, b: Val) -> Option<Val> {
        let va = vector_of(self, a)?;
        let div = |x: f32, y: f32| if x == 0.0 { 0.0 } else { x / y };
        if let Some(vb) = vector_of(self, b) {
            let dim = va.dim.max(vb.dim);
            let r = match symbol {
                "+" => [va.x + vb.x, va.y + vb.y, va.z + vb.z],
                "-" => [va.x - vb.x, va.y - vb.y, va.z - vb.z],
                "*" => [va.x * vb.x, va.y * vb.y, va.z * vb.z],
                "/" => [div(va.x, vb.x), div(va.y, vb.y), div(va.z, vb.z)],
                _ => return None,
            };
            return Some(push_vector(self, dim, r));
        }
        if b.tag != 0x2A {
            return None;
        }
        let k = b.as_f32();
        let r = match symbol {
            "*" => [va.x * k, va.y * k, va.z * k],
            "/" => [va.x / k, va.y / k, va.z / k],
            _ => return None,
        };
        Some(push_vector(self, va.dim, r))
    }

    pub(crate) fn vector_builtin(&self, value: Val, name: &str, args: &[Val]) -> Option<Result<Val, String>> {
        let a = vector_of(self, value)?;
        let error = |message: &str| Some(Err(message.to_owned()));
        match name {
            "Dot" | "Interpolate" => {
                let count = if name == "Dot" { 1 } else { 2 };
                if args.len() != count { return error("wrong number of arguments"); }
                let Some(b) = vector_of(self, args[0]) else { return error("bad vector"); };
                let result = if name == "Dot" {
                    let xy = a.x * b.x + a.y * b.y;
                    Val::num(if a.dim.min(b.dim) == 3 { xy + a.z * b.z } else { xy })
                } else {
                    let t = args[1].as_f32();
                    let blend = |x, y| if t == 0.0 { x } else if t == 1.0 { y } else { x + (y - x) * t };
                    push_vector(self, a.dim.max(b.dim), [blend(a.x, b.x), blend(a.y, b.y), blend(a.z, b.z)])
                };
                Some(Ok(result))
            }
            "Normalize" => {
                let size = (a.x * a.x + a.y * a.y + a.z * a.z).sqrt();
                if size != 0.0 {
                    let inverse = 1.0 / size;
                    if let Some(a) = self.world.vectors.borrow_mut().get_mut(value.data as usize) {
                        a.x *= inverse;
                        a.y *= inverse;
                        a.z *= inverse;
                    }
                }
                Some(Ok(value))
            }
            _ => None,
        }
    }

    /// `new /list(a, b, ...)`: a list of `dims[0]` lists of `dims[1]` ... nulls.
    fn dimensional_list(&self, f: &Frame, dims: &[usize]) -> Val {
        let items = match dims {
            [] => Vec::new(),
            [n] => vec![Val::null(); *n],
            [n, rest @ ..] => (0..*n).map(|_| self.dimensional_list(f, rest)).collect(),
        };
        let id = f.push_list(items);
        Val { tag: 0x28, data: id }
    }

    /// The legacy sound sends (0x06, 0xd5): play `file` on the target's clients.
    fn send_legacy_sound(&self, target: Val, file: Val, repeat: bool, wait: bool, channel: f32, volume: f32) {
        use super::super::net::messages::SoundFields;
        if !matches!(file.tag, 0x27 | 0x0c) {
            return;
        }
        let Some(clients) = self.wire_targets(&target) else { return };
        // DD's plain Sound state, then the opcode's own arguments.
        let mut fields = SoundFields::plain(file.data);
        fields.repeat = u8::from(repeat);
        fields.wait = u8::from(wait);
        fields.channel = channel.clamp(-32768.0, 32767.0) as i16;
        fields.volume = super::super::net::messages::sound_volume_byte(volume);
        self.outbound.borrow_mut().push(Outbound::Sound { clients, sound: fields });
    }

    /// `call_ext(lib, func)(args)` (0x116, and 0x117 with an arglist's items). A
    /// Byondapi function (`byond:` / `byond,await:`, runtime/byondapi.rs) takes values
    /// instead of text and may park the proc on an await.
    fn call_ext(&self, f: &Frame, depth: usize, library: Val, function: Val, args: &[Val]) -> Result<super::byondapi::ApiCall, String> {
        // vc: bridge
        if let Some(result) = crate::engine::bridge::try_call(self, f, depth, library, function, args) {
            return result;
        }
        let function = self.render_val(&function);
        let library = self.render_val(&library);
        if super::byondapi::parse_function(&function).is_some() {
            return self.byondapi_call(f, depth, &library, &function, args.to_vec());
        }
        let file_name = library.rsplit(['/', '\\']).next().unwrap_or("");
        let debug_callext = self.debug.callext;
        let val_path = |v: &Val| -> String {
            if v.tag == 0x06 || v.tag == 0x27 {
                self.string_of(v.data)
            } else {
                self.render_val(v)
            }
        };
        // Real native library first (see runtime/native.rs). DM passes every
        // argument as text; strings and file references pass their raw path.
        let rendered: Vec<String> = args.iter().map(&val_path).collect();
        // DM_DEBUG_CALLEXT=1: show each argument (its value tag and the text
        // actually passed) and the result, truncated, to compare with what
        // DreamDaemon would pass.
        let clip = |s: &str| -> String {
            let mut t: String = s.chars().take(300).collect();
            if s.chars().count() > 300 {
                t.push_str("...");
            }
            t
        };
        if debug_callext {
            eprintln!("[callext] lib={library:?} fn={function:?} argc={}", args.len());
            for (i, (v, text)) in args.iter().zip(&rendered).enumerate() {
                eprintln!("[callext]   arg{i} tag=0x{:02x} {:?}", v.tag, clip(text));
            }
        }
        let native_result = super::native::call(&self.base_dir, &library, &function, &rendered);
        if debug_callext {
            match &native_result {
                Ok(text) => eprintln!("[callext]   -> {:?}", clip(text)),
                Err(e) => eprintln!("[callext]   -> error: {e}"),
            }
        }
        let native_failed = match &native_result {
            Ok(_) => false,
            Err(e) => {
                super::native::warn_once(&library, &function, e);
                true
            }
        };
        // A library or function that can't be loaded is a runtime error in dd.exe, with
        // the Windows text below (probe `worldfix`). The libraries covered by the listed
        // compatibility shims (rust_g's fallback, the Lua libraries fexists() reports)
        // keep returning null.
        let shimmed = super::native::shimmed_library(&library);
        if !shimmed
            && matches!(
                native_result,
                Err(super::native::NativeError::Load(_) | super::native::NativeError::MissingFunction { .. })
            )
        {
            return Err(super::native::missing_procedure_error());
        }
        let result = if let Ok(text) = native_result {
            Val { tag: 0x06, data: self.alloc_string(text) }
        } else if native_failed && matches!(file_name, "rust_g" | "rust_g.dll" | "librust_g.so") {
            // Compatibility shim, used only when no 64-bit rust_g can be loaded:
            // the handful of rust_g file functions needed to boot, reimplemented.
            let text = match (function.as_str(), args) {
                ("file_read", [path, ..]) => {
                    let path = self.resolve_path(&val_path(path));
                    Some(std::fs::read_to_string(path).unwrap_or_default())
                }
                ("file_write", [text, path, ..]) => {
                    let body = self.render_val(text);
                    let path = self.resolve_path(&val_path(path));
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&path, body);
                    Some(String::new())
                }
                ("file_append", [text, path, ..]) => {
                    let body = self.render_val(text);
                    let path = self.resolve_path(&val_path(path));
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                        .and_then(|mut fh| std::io::Write::write_all(&mut fh, body.as_bytes()));
                    Some(String::new())
                }
                ("file_exists", [path, ..]) => {
                    let path = self.resolve_path(&val_path(path));
                    Some(if path.exists() { "true".into() } else { "false".into() })
                }
                ("hash_file", [algo, path, ..]) if self.render_val(algo) == "md5" => {
                    let path = self.resolve_path(&self.render_val(path));
                    Some(std::fs::read(path).map(|bytes| Self::md5_text(&bytes)).unwrap_or_default())
                }
                _ => None,
            };
            text.map_or_else(Val::null, |text| Val { tag: 0x06, data: self.alloc_string(text) })
        } else {
            Val::null()
        };
        Ok(super::byondapi::ApiCall::Value(result))
    }

    /// `world.loop_checks`, which defaults to on.
    pub(crate) fn loop_checks_on(&self) -> bool {
        let Some(id) = self.strings.iter().position(|s| s == "loop_checks") else {
            return true;
        };
        let id = id as u32;
        if self.world.initial_fields.contains_key(&id) || self.world.dynamic_fields.borrow().contains_key(&id) {
            self.truthy(&self.world.get(id))
        } else {
            true
        }
    }

    #[cold]
    #[inline(never)]
    fn scrub_frame_after_hard_delete(&self, f: &mut Frame, stack: &mut [Val], del_epoch: &mut u64) -> bool {
        let now = self.exec.hard_delete_epoch.get();
        let src_dead = self.exec.with_hard_deletes_since(*del_epoch, |vals, tiles| {
            super::spatial::scrub_frame_matching(f, stack, |v| {
                super::spatial::matches_delete_log(vals, tiles, v)
            })
        });
        *del_epoch = now;
        src_dead
    }

    fn exec_body<const DECODED: bool, const TICK: bool>(&self, words: &[u32], f: &mut Frame, depth: usize, stack: &mut Vec<Val>,
        mut pc: usize, capture: bool, decoded: &[Instruction], del_epoch: &mut u64) -> Result<Outcome, String> {
        let fields = self.plain_class_fields.sites.get(self, f.proc_index, words);
        let mut budget: u64 = 0;
        #[cfg(feature = "opcode-sampling")]
        let sampler = self.round_profile.as_ref().map(|p| &p.sampler);
        #[cfg(feature = "opcode-sampling")]
        let sample_proc = self.exec.cur_proc.get().min(self.proc_paths.len());
        #[cfg(feature = "opcode-sampling")]
        let _sample_frame = sampler.map(|s| s.frame(sample_proc));
        // Per-op observers and boot checkpoints need the original dispatch boundary.
        let pair = !(cfg!(feature = "opcode-sampling") && self.round_profile.is_some())
            && !capture && !self.debug.profile && !self.debug.profile_ops && !self.debug.mi
            && f.world.region_profile.is_none();
        #[cfg(feature = "level-check")]
        let check = self.world.region_profile.as_ref().and_then(|p| p.checker.as_ref()).filter(|c| c.active());
        let fuse_signals = pair && !cfg!(feature = "vm-counters") && self.native_sample_proc != Some(f.proc_index);
        let signal_dispatch = self.signal_dispatch.as_ref().filter(|s| fuse_signals && s.matches(self, f, words));
        let mut temporary_argument = None;
        // Where the last compound assignment's variable operand starts: `PushEval`
        // (0x13f) decodes and reads it again when the assignment is used as a value
        // (`y = max(x += 5, 0)`), as dd.exe re-evaluates the previous instruction's operand.
        let mut last_aug_operand: Option<usize> = None;
        if fuse_signals && pc == 0 && let (Some(plan), Some(fields)) = (&self.signal_registration, fields)
            && let Some(next) = plan.enter(self, f, words, fields, &mut last_aug_operand)?
        {
            pc = next;
        }
        while pc < words.len() {
            if self.exec.hard_delete_epoch.get() != *del_epoch
                && self.scrub_frame_after_hard_delete(f, stack, del_epoch)
            {
                return Ok(Outcome::Done(Val::null()));
            }
            budget += 1;
            if capture && budget % 128 == 0 {
                crate::profiler::checkpoint(&self.exec.call_stack);
            }
            if budget % 16384 == 0 && self.boot_progress.is_some() {
                self.boot_progress("bytecode", false, Some(pc));
            }
            while pair && budget % 16384 != 16383
                && (TICK || self.exec.text_dispatch.get() != super::refcount::TextDispatch::Pending) {
                // Branches still land on original word offsets. Consume a marker only
                // when it is actually reached, so a jump past it inherits the old line.
                let prefix = words[pc];
                let next = match prefix {
                    0x85 if pc + 2 < words.len() => {
                        self.note_dbg_line(f, words[pc + 1]);
                        Some(pc + 2)
                    }
                    0x33 => {
                        if let Some((value, next)) = self.frame_operand(f, words, pc + 1) {
                            stack.push(self.live_operand(f, value));
                            Some(next)
                        } else if TICK && let Some(site) = fields.and_then(|sites| sites.at(words, pc))
                            && let Some(value) = site.read_fast(self, f)?
                        {
                            stack.push(value);
                            Some(site.next)
                        } else { None }
                    }
                    // Tick collection never settles an outer operand stack during
                    // a member access. The site retains its normal accessor and
                    // diagnostics, including the generic fallback.
                    0x34 | 0x35 if TICK => {
                        if let Some(site) = fields.and_then(|sites| sites.at(words, pc)) {
                            let value = stack.last().copied().unwrap_or_else(Val::null);
                            if site.write_fast(self, f, value)? {
                                last_aug_operand = Some(pc + 1);
                                if prefix == 0x34 { stack.pop(); }
                                Some(site.next)
                            } else { None }
                        } else { None }
                    }
                    0x3e..=0x41 if stack.len() >= 2 => {
                        let start = stack.len() - 2;
                        let (a, b) = (stack[start], stack[start + 1]);
                        if a.tag == 0x2a && b.tag == 0x2a && (prefix != 0x41 || b.as_f32() != 0.0) {
                            let (x, y) = (a.as_f32(), b.as_f32());
                            stack[start] = Val::num(match prefix { 0x3e => x + y, 0x3f => x - y, 0x40 => x * y, _ => x / y });
                            stack.pop();
                            Some(pc + 1)
                        } else { None }
                    }
                    0x51 => { stack.pop(); Some(pc + 1) }
                    0x10 | 0x11 if pc + 1 < words.len() => {
                        Some(if f.flag == (prefix == 0x10) { words[pc + 1] as usize } else { pc + 2 })
                    }
                    0x50 if pc + 2 < words.len() => {
                        stack.push(Val::num(words[pc + 1] as i32 as f32));
                        Some(pc + 2)
                    }
                    _ => None,
                };
                let Some(next) = next else { break };
                #[cfg(feature = "vm-counters")]
                crate::vm_counters::instruction(prefix);
                budget += 1;
                pc = next;
                if pc >= words.len() { break; }
            }
            if pc >= words.len() { break; }
            #[cfg(feature = "level-check")]
            if let Some(check) = check {
                check.opcode(f, words, pc, stack);
            }
            let here = pc;
            let instruction = DECODED.then(|| decoded[pc]);
            let op = instruction.map_or_else(|| words[pc], |i| i.opcode);
            let text_dispatch = self.exec.text_dispatch.get();
            if !TICK && text_dispatch == super::refcount::TextDispatch::Pending {
                self.settle_text_dispatch(f, stack);
            }
            let _operands = if !TICK && text_dispatch != super::refcount::TextDispatch::TickCollector {
                if stack.is_empty() {
                    None
                } else {
                    let operands = callback_operands(op, words.get(pc + 1), stack);
                    if operands.is_empty() { None } else { self.save_dispatch_operands(operands) }
                }
            } else {
                None
            };
            let _appearance_operands = if (TICK || text_dispatch == super::refcount::TextDispatch::TickCollector)
                && self.exec.appearance_ref_used.get() && !stack.is_empty()
            {
                let operands = callback_operands(op, words.get(pc + 1), stack);
                if operands.is_empty() { None } else { self.save_appearance_operands(operands) }
            } else {
                None
            };
            #[cfg(feature = "vm-counters")]
            crate::vm_counters::instruction(op);
            #[cfg(feature = "opcode-sampling")]
            if let Some(s) = sampler { s.opcode(sample_proc, op); }
            let target_proc = if self.debug.profile {
                let cur = self.exec.cur_proc.get();
                self.proc_paths.get(cur).and_then(|p| match p.as_str() {
                    "/atom/movable/proc/grant_language"
                    | "/atom/movable/proc/get_language_holder"
                    | "/datum/language_holder/proc/grant_language"
                    | "/datum/language_holder/proc/gain_partial_understanding_from_language"
                    | "/datum/language_holder/proc/calculate_best_mutual_language"
                    | "/datum/controller/subsystem/early_assets/Initialize"
                    | "/datum/controller/subsystem/garbage/proc/HandleQueue"
                    | "/datum/map_generator/cave_generator/generate_terrain"
                    | "/datum/map_generator/cave_generator/populate_terrain"
                    | "/datum/map_generator/cave_generator/proc/generate_terrain_with_biomes"
                    | "/datum/map_generator/cave_generator/proc/populate_terrain_with_biomes" => Some(cur),
                    _ => None,
                })
            } else {
                None
            };
            let _op_timer = self.debug.profile_ops.then(|| OpTimer {
                op,
                target: target_proc,
                started: Some(std::time::Instant::now()),
            });
            if self.debug.mi
                && self.proc_paths.get(self.exec.cur_proc.get()).map(|p| p.ends_with("/datum/controller/master/Initialize")).unwrap_or(false)
            {
                self.typekey_sets.set(pc as u32);
            }
            pc += 1;
            match op {
                0x00 => return Ok(Outcome::Done(f.dot)),
                0x01 | 0xcf => {
                    let arglist = (op == 0xcf).then(|| stack.pop().unwrap_or_else(Val::null));
                    let mut named: Vec<(String, Val)> = Vec::new();
                    let mut nargs = if let Some(raw_arglist) = arglist {
                        if raw_arglist.tag == 0x28 {
                            // `new T(a = 1)` arrives as an assoc list whose *numeric*
                            // keys are positional slots (1-based) and whose string
                            // keys are named parameters. Both halves matter: reading
                            // only the positional part lost `volume = 40`, and
                            // reading only the keys turned the parameter *names*
                            // into argument values.
                            let mut positional: Vec<(usize, Val)> = Vec::new();
                            for (key, value) in f.lists().values_of(raw_arglist.data) {
                                match key.tag {
                                    0x2a if key.as_f32() >= 1.0 => {
                                        positional.push((key.as_f32() as usize, value));
                                    }
                                    0x06 => named.push((self.string_of(key.data), value)),
                                    _ => {}
                                }
                            }
                            if positional.is_empty() {
                                // `new T(arglist(L))` passes a plain list: its unkeyed
                                // items are positional. A keyed item is a named
                                // argument, not a value (`sound(volume = 40)` has no
                                // file; probe soundargs T3).
                                let lists = f.lists();
                                f.list_keys(raw_arglist.data).into_iter()
                                    .filter(|item| lists.get(raw_arglist.data, *item).is_none())
                                    .collect()
                            } else {
                                positional.sort_by_key(|(slot, _)| *slot);
                                let mut args = Vec::new();
                                for (slot, value) in positional {
                                    while args.len() + 1 < slot {
                                        args.push(Val::null());
                                    }
                                    args.push(value);
                                }
                                args
                            }
                        } else {
                            Vec::new()
                        }
                    } else {
                        let argc = *words.get(pc).ok_or("missing constructor argument count")? as usize;
                        pc += 1;
                        pop_arguments(stack, argc)
                    };
                    let mut tp = stack.pop().unwrap_or(Val::null());
                    let prototype_init = if tp.tag == PROTOTYPE_TAG {
                        let &(kind, init) = self.instance_prototypes.get(tp.data as usize).ok_or("bad type")?;
                        tp = kind;
                        Some(init)
                    } else { None };
                    if tp.tag == 0x59
                        && self.class_paths.get(tp.data as usize).is_some_and(|p| p == "/pixloc")
                    {
                        stack.push(self.make_pixloc(f, &nargs)?);
                        continue;
                    }
                    if tp.tag == 0x28 {
                        // `new /list(a, b, ...)` nests one list per dimension. Each size is
                        // truncated; a negative or non-number size is 0 (dd.exe).
                        let dims: Vec<usize> = nargs.iter()
                            .map(|v| (v.as_f32().trunc().max(0.0) as usize).min(1_000_000))
                            .collect();
                        stack.push(self.dimensional_list(f, &dims));
                        continue;
                    }
                    if tp.tag == 0x27 {
                        let path_id = nargs
                            .first()
                            .map(|v| {
                                if v.tag == 0x06 {
                                    v.data
                                } else {
                                    let t = self.render_val(v);
                                    self.alloc_string(t)
                                }
                            })
                            .unwrap_or(0);
                        stack.push(Val { tag: 0x27, data: path_id });
                        continue;
                    }
                    // `0x24` is a built-in type path (`/sound`, `/savefile`,
                    // `/generator`, `/regex`, `/matrix`). BYOND compiles these
                    // as that tag instead of a DMB class, so they are absent
                    // from the class table; `new` on one builds a built-in
                    // datum. The same path can also arrive as a plain string,
                    // so both forms resolve through one path.
                    if self.debug.new {
                        let text = if matches!(tp.tag, 0x06 | 0x24) {
                            self.string_of(tp.data)
                        } else {
                            String::new()
                        };
                        eprintln!(
                            "[new] tag=0x{:02x} data={} text={text:?} class_paths_has={} nclasses={}",
                            tp.tag,
                            tp.data,
                            self.class_paths.iter().any(|c| *c == text),
                            self.class_paths.len()
                        );
                    }
                    // Built-in type paths reach `new` in two forms:
                    //   * `0x06` a string (`"/sound"`),
                    //   * `0x24` a built-in type id (`0` is `/savefile`).
                    // The generator/regex/matrix/database datums are real DMB
                    // classes (`0x20`), so they already take the class path.
                    let builtin_path = match tp.tag {
                        0x24 => builtin_type_path(tp.data).map(str::to_owned),
                        0x06 => Some(self.string_of(tp.data)),
                        _ => None,
                    }
                    .filter(|p| {
                        matches!(
                            p.as_str(),
                            "/sound" | "/savefile" | "/generator" | "/regex" | "/matrix" | "/database"
                        )
                    })
                    // `generator()` compiles to `new "/generator"`; with the stddef class
                    // present it runs /generator/New (MakeGenerator), as dd.exe does.
                    .filter(|p| p != "/generator" || self.class_by_path("/generator").is_none());
                    // `new` on a verb typepath is not an object allocation: dd.exe
                    // returns the verb path itself and, when a location is passed,
                    // adds it to that location's `verbs` list.
                    let verb_proc = match tp.tag {
                        0x26 => Some(tp.data as usize),
                        0x06 | 0x24 => {
                            let text = self.string_of(tp.data);
                            self.proc_index.get(&text).copied()
                        }
                        _ => None,
                    }
                    .filter(|&i| self.proc_paths.get(i).is_some_and(|p| p.contains("/verb/")));
                    if let Some(proc) = verb_proc {
                        let verb = Val { tag: 0x26, data: proc as u32 };
                        let verbs_id = self.strings.iter().position(|s| s == "verbs").map(|i| i as u32);
                        if let (Some(vid), Some(&loc)) = (verbs_id, nargs.first())
                            && loc.tag == 0x29
                        {
                            let heap = f.heap();
                            let list = verb_list(heap, loc.data, vid, || f.push_list(Vec::new()));
                            let list = match heap.allocated_class(loc.data).and_then(|class| {
                                class_default_value(
                                    f.world.class_defaults.as_slice(),
                                    f.world.class_tags.as_slice(),
                                    class,
                                    vid,
                                )
                            }) {
                                Some(def) if def.tag == 0x28 && def.data == list => {
                                    let copied = f.push_list(f.lists().positional_items(list));
                                    heap.allocated_set(loc.data, vid, Val { tag: 0x28, data: copied });
                                    copied
                                }
                                _ => list,
                            };
                            f.world.verb_lists.borrow_mut().insert(list);
                            let lists = f.lists();
                            if !lists.contains(list, verb) {
                                lists.dirty(list);
                                lists.insert_items(list, 0, &[verb]);
                            }
                            self.mark_verbs_dirty(loc.data);
                        }
                        stack.push(verb);
                        continue;
                    }
                    if let Some(path) = builtin_path {
                        if let Some(builtin) = self.builtin_datum_new_named(&path, &nargs, &named, f) {
                            // stddef's /sound/New copies scalar files into the resource
                            // cache, but deliberately preserves a file list as supplied.
                            if path == "/sound" && let Some(&proc) = self.proc_index.get("/sound/New") {
                                if let Some(list) = arglist.filter(|v| v.tag == 0x28) {
                                    nargs = self.bind_arglist(proc, list, f)?;
                                }
                                self.call_frame(proc, nargs, depth + 1, builtin, f)?;
                                if self.exec.suspended.get() {
                                    self.suspend_frame(words, pc, stack, f, ResumeAction::PushConst(builtin), *del_epoch);
                                    return Ok(Outcome::Yielded);
                                }
                            }
                            stack.push(builtin);
                        } else {
                            self.diagnose(f, format!("new on unsupported built-in type {path}"));
                            stack.push(Val::null());
                        }
                        continue;
                    }
                    // A zero-argument `new /icon()` is a zero-sized icon value.
                    // The compiler emits it either as the string path `/icon` or
                    // as the DMB's class id, so recognize both forms. `icon(file,
                    // state)` also uses `new /icon`, but it carries source/state
                    // arguments and must keep the normal constructor path.
                    let is_icon_path = (tp.tag == 0x06 && self.string_of(tp.data) == "/icon")
                        || (matches!(tp.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | 0x3F)
                            && self.class_paths.get(tp.data as usize).is_some_and(|path| path == "/icon"));
                    if is_icon_path
                        && named.is_empty()
                        && arglist.is_none()
                        && (nargs.is_empty() || nargs.iter().all(|value| value.tag == 0))
                    {
                        stack.push(self.new_empty_icon());
                        continue;
                    }
                    let class_id = if tp.tag == 0x06 && self.string_of(tp.data) == "/icon" {
                        self.class_by_path("/icon")
                            .ok_or("DMB is missing its /icon class")? as u32
                    } else if tp.tag == 0x06 && self.string_of(tp.data) == "/generator" {
                        self.class_by_path("/generator")
                            .ok_or("DMB is missing its /generator class")? as u32
                    } else if matches!(tp.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | 0x3F)
                        && (tp.data as usize) < self.class_paths.len()
                    {
                        // 0x3F: an /image or /mutable_appearance type path.
                        tp.data
                    } else if tp.tag == 0x00 {
                        return Err("Cannot create objects of type null.".into());
                    } else {
                        // Never silently instantiate class id 0.
                        self.diagnose(f, format!("new on unsupported type value {}", self.describe_arg(f, tp)));
                        stack.push(Val::null());
                        continue;
                    };
                    if let Some(count) = self.created_cfg.get()
                        && self.class_paths[class_id as usize].contains("config_entry") {
                        self.created_cfg.set(Some(count + 1));
                    }
                    let constructor = self.find_new_proc(class_id);
                    let tag = f.world.class_tags[class_id as usize];
                    if op == 0xcf
                        && constructor.is_none()
                        && !matches!(tag, 0x08..=0x0b)
                        && tp.tag != 0x3F
                        && !self.is_image_family(class_id)
                        && !matches!(
                            self.class_paths.get(class_id as usize).map(String::as_str),
                            Some("/icon" | "/matrix" | "/regex" | "/generator" | "/database" | "/database/query" | "/savefile" | "/sound" | "/exception")
                        )
                    {
                        return Err("illegal use of list2args() or named parameters".into());
                    }
                    if let (Some(list), Some(proc)) = (arglist.filter(|v| v.tag == 0x28), constructor) {
                        nargs = self.bind_arglist(proc, list, f)?;
                    }
                    // Class defaults are resolved lazily on field reads. The
                    // new opcode used to copy ~174 entries into every object,
                    // which is what made a TG world grow to several GB.
                    let type_tag = f.world.class_path_tag(class_id as usize);
                    let mut fields = smallvec::SmallVec::<[(u32, Val); 2]>::new();
                    fields.push((self.type_field, Val { tag: type_tag, data: class_id }));
                    if type_tag == IMAGE_PATH {
                        let mut defaults = HashMap::new();
                        self.image_defaults(class_id, &mut defaults);
                        fields.extend(defaults);
                    }
                    let location = nargs.first().copied().unwrap_or_else(Val::null);
                    let replaced_turf = tag == 0x0a && location.tag == 0x29
                        && f.world.grid.borrow().positions.contains_key(&location.data)
                        && object_tag(f, location.data) == 0x0a;
                    // A turf created over another turf inherits its area even when
                    // the location is not in the grid's turf table (a previous raw
                    // turf swap can leave it out). Otherwise /turf/Initialize reads
                    // a null `loc` and reports `Cannot read null.area_has_base_lighting`.
                    let heap = f.heap();
                    let area = if replaced_turf {
                        heap.own(location.data, f.world.loc_id_spatial)
                    } else if tag == 0x0a && location.tag == 0x29 {
                        heap.loc_of(location.data).map(Val::object)
                    } else {
                        None
                    };
                    // Raw turf replacement retires the old generation's DM fields. Give an
                    // opted-in lighting holder the same ownership/lifecycle as an eager one.
                    if replaced_turf {
                        self.observe_lighting_turf(location);
                    }
                    if let Some(area) = area {
                        fields.push((f.world.loc_id_spatial, area));
                    }
                    let id = if replaced_turf {
                        let id = location.data;
                        if area.is_some() { heap.retire_turf_area(id); }
                        if let Some(tiles) = self.world.tiles.as_deref() {
                            crate::engine::level::vertical::retire_air(self, tiles, id);
                        }
                        heap.replace(id, class_id, &fields);
                        id
                    } else {
                        heap.alloc_for_constructor(class_id, &fields)
                    };
                    // This opcode historically claimed the inherited turf loc as an edge.
                    // Other turf loc writes use the heap's untracked map link. A turf
                    // replaced in place keeps the claim (or lack of one) it had.
                    if let Some(area) = area.filter(|_| !replaced_turf) {
                        counted::track_add(&f.world.ref_counts, area);
                    }
                    let obj = Val::object(id);
                    f.world.dir_set.init_image_family(id, class_id);
                    if matches!(tag, 0x08 | 0x09 | 0x0a | 0x0b) {
                        if replaced_turf {
                            f.world.light_turf_replaced(id);
                            f.world.liquid_turf_replaced(id);
                            f.world.note_mutation(MapMutation::Visual(id));
                        } else {
                            f.world.note_mutation(MapMutation::Created(id));
                        }
                    }
                    if matches!(tag, 0x08 | 0x09) {
                        set_loc(f, id, location);
                    }
                    if tag == 0x08 {
                        self.claim_mob_default_key(f, obj, class_id, depth)?;
                    }
                    self.run_initializers(class_id, obj, depth, Some(f))?;
                    if let Some(init) = prototype_init.filter(|&init| init != 0xFFFF && init != u32::MAX) {
                        self.call_frame(init as usize, Vec::new(), depth + 1, obj, f)?;
                    }
                    if let Some(proc) = constructor {
                        if depth > 200 {
                            return Err("new depth exceeded".into());
                        }
                        self.call_frame(proc, nargs, depth + 1, obj, f)?;
                    } else if f.heap().class_of(id).is_some_and(|class| self.is_image_family(class)) {
                        if self.is_image_value(f, obj) {
                            self.apply_image_args(f, id, &nargs, &named)?;
                        } else if let Some(result) = self.image_builtin_new(obj, &nargs, f) {
                            result?;
                        }
                    }
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::PushConst(obj), *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    if replaced_turf && let Some(tiles) = self.world.tiles.as_deref() {
                        crate::engine::level::vertical::replaced(self, tiles, id);
                    }
                    // Only now is `obj` about to be owned by the caller's stack
                    // or a local. Queueing it earlier let a constructor's exit
                    // safe point reclaim an object that had no owner yet.
                    counted::candidate(&f.world.ref_counts, obj);
                    stack.push(obj);
                }
                0x09b => {
                    let dst = stack.pop().unwrap_or(Val::null());
                    let src = stack.pop().unwrap_or(Val::null());
                    let ok = self.copy_path(src, &self.render_val(&dst));
                    stack.push(Val::num(if ok { 1.0 } else { 0.0 }));
                }
                0x0b2 => {
                    let l = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let top = *stack.last().unwrap_or(&Val::null());
                    if self.truthy(&top) {
                        pc = l;
                    } else {
                        stack.pop();
                    }
                }
                0x0b3 => {
                    let l = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let top = *stack.last().unwrap_or(&Val::null());
                    if !self.truthy(&top) {
                        pc = l;
                    } else {
                        stack.pop();
                    }
                }
                0x0b4 => {
                    let p = stack.pop().unwrap_or(Val::null());
                    let raw = self.string_of(p.data);
                    self.savefile_fdel(f, &self.resolve_path(&raw));
                    let ok = self.delete_path(&raw);
                    stack.push(Val::num(if ok { 1.0 } else { 0.0 }));
                }
                0x0d => {
                    let v = stack.pop().unwrap_or(Val::null());
                    f.flag = self.truthy(&v);
                    if pair && budget % 16384 != 16383
                        && let Some(&jump @ (0x10 | 0x11)) = words.get(pc)
                        && let Some(&target) = words.get(pc + 1)
                    {
                        #[cfg(feature = "vm-counters")]
                        crate::vm_counters::instruction(jump);
                        budget += 1;
                        pc = if f.flag == (jump == 0x10) { target as usize } else { pc + 2 };
                    }
                }
                0x0da => {
                    let seed = stack.pop().unwrap_or(Val::null());
                    *self.rng.borrow_mut() = super::pure::MtRand::new(trunc_to_i32(seed.as_f32()) as u32);
                }
                0x0e => {
                    let v = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(if self.truthy(&v) { 0.0 } else { 1.0 }));
                }
                0x0f => {
                    pc = *words.get(pc).unwrap_or(&0) as usize;
                }
                0x0f8 => {
                    pc = *words.get(pc).unwrap_or(&0) as usize;
                    if self.loop_back_jump(words, f, stack, pc) {
                        return Ok(Outcome::Yielded);
                    }
                }
                0x0f9 => {
                    let l = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    if f.flag {
                        pc = l;
                    }
                    if self.loop_back_jump(words, f, stack, pc) {
                        return Ok(Outcome::Yielded);
                    }
                }
                0x0fa => {
                    let l = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    if !f.flag {
                        pc = l;
                    }
                    if self.loop_back_jump(words, f, stack, pc) {
                        return Ok(Outcome::Yielded);
                    }
                }
                0x0fb => {
                    let n = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    for _ in 0..n {
                        stack.pop();
                    }
                }
                0x10 => {
                    let l = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    if f.flag {
                        pc = l;
                    }
                }
                0x109 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let digest = match v.tag {
                        0x06 => Some(Self::md5_text(self.string_of(v.data).as_bytes())),
                        0x0c => self.icon_store.digest_resource(v.data, Self::md5_text),
                        0x27 | PIXELS => self.file_bytes(v).map(|bytes| Self::md5_text(&bytes)),
                        _ => None,
                    };
                    stack.push(digest.map_or_else(Val::null, |text| Val { tag: 0x06, data: self.alloc_string(text) }));
                }
                0x10a => {
                    // text2path(T): only text resolves; anything else is null (dd.exe).
                    let v = stack.pop().unwrap_or(Val::null());
                    let out = if v.tag == 0x06 { self.text_to_path(&self.string_of(v.data)) } else { Val::null() };
                    stack.push(out);
                }
                0x11 => {
                    let l = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    if !f.flag {
                        pc = l;
                    }
                }
                0x116 => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let start = stack.len().checked_sub(argc).ok_or("missing external call arguments")?;
                    let args = stack.split_off(start);
                    let function = stack.pop().unwrap_or_else(Val::null);
                    let library = stack.pop().unwrap_or_else(Val::null);
                    let temporary = temporary_argument.take().filter(|t: &TemporaryArgument| t.call_pc == here
                        && args.iter().rev().nth(t.after).is_some_and(|v| v.tag == 6 && v.data == t.id)
                        && function.tag == 6 && library.tag == 6
                        && matches!(self.string_of(function.data).as_str(), "file_append" | "dmi_create_png" | "log_write")
                        && matches!(self.string_of(library.data).rsplit(['/', '\\']).next(),
                            Some("rust_g" | "rust_g.dll" | "rust_g64.dll" | "librust_g.so")));
                    if temporary.is_some() { self.exec.private_native_arg.set(true); }
                    let result = self.call_ext(f, depth, library, function, &args);
                    let private = temporary.is_some() && self.exec.private_native_arg.replace(false);
                    let result = result?;
                    if let (Some(t), super::byondapi::ApiCall::Value(v)) = (temporary, &result)
                        && !(v.tag == 6 && v.data == t.id) {
                        self.world.dyn_strings.borrow_mut().release_native_arg(self.strings, t.id, t.len, t.proc, private);
                    }
                    match result {
                        super::byondapi::ApiCall::Value(v) => stack.push(v),
                        super::byondapi::ApiCall::Wait(h) => {
                            crate::engine::park::park(self, words, pc, stack, f, h);
                            return Ok(Outcome::Yielded);
                        }
                        super::byondapi::ApiCall::Await(id) => {
                            self.byondapi_park(words, pc, stack, f, id);
                            return Ok(Outcome::Yielded);
                        }
                    }
                }
                0x12 => return Ok(Outcome::Done(stack.pop().unwrap_or(Val::null()))),
                0x12a => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    // `matrix(a,b,c,d,e,f)` pushes its components in order; the
                    // stack pops them back-to-front.
                    let mut args: Vec<Val> = (0..argc)
                        .filter_map(|_| stack.pop())
                        .collect();
                    args.reverse();
                    stack.push(self.matrix_new(f, &args)?);
                }
                0x12c => {
                    let catch_pc = *words.get(pc).ok_or("missing try label")? as usize;
                    pc += 1;
                    f.tries.push(TryFrame { start: here, catch_pc, depth: stack.len() });
                    self.exec.open_tries.set(self.exec.open_tries.get() + 1);
                }
                0x12d => {
                    let v = stack.pop().unwrap_or_else(Val::null);
                    let text = self.render_val(&v);
                    if let Some(old) = self.exec.pending_throw.replace(Some(v)) {
                        counted::candidate(&f.world.ref_counts, old);
                    }
                    return Err(text);
                }
                0x12e | 0x12f => {
                    let dest = *words.get(pc).ok_or("missing try jump label")? as usize;
                    self.leave_tries(f, dest);
                    pc = dest;
                    if op == 0x12f && self.loop_back_jump(words, f, stack, pc) {
                        return Ok(Outcome::Yielded);
                    }
                }
                0x130 | 0x131 | 0x151 | 0x152 => {
                    let end = stack.pop().unwrap_or_else(Val::null);
                    let start = stack.pop().unwrap_or_else(Val::null);
                    let repl = stack.pop().unwrap_or_else(Val::null);
                    let needle = stack.pop().unwrap_or_else(Val::null);
                    let hay = stack.pop().unwrap_or_else(Val::null);
                    if self.regex_store.contains(needle) {
                        stack.push(self.regex_replace(f, needle, hay, repl, start, end, op >= 0x151, depth)?);
                        continue;
                    }
                    if hay.tag != 0x06 {
                        // dd.exe: replacetext() on a non-text haystack is empty.
                        stack.push(Val::null());
                        continue;
                    }
                    // 0x130/0x151 are the case-insensitive text variants;
                    // 0x131/0x152 are their case-sensitive Ex counterparts.
                    // The 0x151 pair only differs in that Start/End count
                    // characters rather than bytes, which replace_text_impl
                    // already does.
                    let case_insensitive = matches!(op, 0x130 | 0x151);
                    let out = self.replace_text_impl(&self.render_val(&hay), &self.render_val(&needle),
                        &self.render_val(&repl), start.as_f32() as i64, end.as_f32() as i64, case_insensitive, op >= 0x151);
                    let id = self.alloc_string(out);
                    stack.push(Val { tag: 0x06, data: id });
                }

                0x138 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let out = self.json_encode_val(f, &v);
                    self.push_generated_text(out, words, &mut pc, &mut budget, pair && _operands.is_none(), f, stack, &mut temporary_argument);
                }
                0x139 | 0x168 => {
                    let mut flags = 2_u16;
                    if op == 0x168 {
                        let argc = *words.get(pc).unwrap_or(&0);
                        pc += 1;
                        if argc == 0 {
                            stack.push(Val::null());
                            continue;
                        }
                        if argc >= 2 {
                            flags = stack
                                .get(stack.len().saturating_sub(argc as usize) + 1)
                                .copied()
                                .map_or(0, super::json::json_flags);
                            stack.truncate(stack.len().saturating_sub(argc as usize - 1));
                        }
                    }
                    let v = stack.pop().unwrap_or(Val::null());
                    let text = if v.tag == 0x06 {
                        Some(self.string_rc(v.data))
                    } else {
                        None
                    };
                    let out = self.decode_json(f, text.as_deref().map_or("", String::as_str), flags)?;
                    stack.push(out);
                }
                // `_dm_database(src, op, ...)`: the /database built-in procs (database.rs).
                0x12b => {
                    let argc = *words.get(pc).ok_or("missing Database argument count")? as usize;
                    pc += 1;
                    let start = stack.len().checked_sub(argc).ok_or("missing Database arguments")?;
                    let args: Vec<Val> = stack.split_off(start);
                    stack.push(self.database_op(f, &args)?);
                }
                0x13a => {
                    let count = words[pc];
                    pc += 1;
                    let flags = if count >= 2 { stack.pop().unwrap_or_else(Val::null) } else { Val::null() };
                    let pattern = if count >= 1 { stack.pop().unwrap_or_else(Val::null) } else { Val::null() };
                    let src = if count == 3 { Some(stack.pop().unwrap_or_else(Val::null)) } else { None };
                    if count > 3 {
                        return Err("invalid operand count for RegexNew".into());
                    }
                    stack.push(self.regex_new(f, src, pattern, flags)?);
                }
                0x13b => {
                    // `filter()` builds its named-argument list just before this opcode.
                    let args = stack.pop().unwrap_or_else(Val::null);
                    stack.push(self.make_filter(f, args)?);
                }
                0x13c => {
                    let v = *stack.last().unwrap_or(&Val::null());
                    stack.push(v);
                }
                0x13d | 0x13e => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let label = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    if v.tag == 0x00 {
                        if op == 0x13d {
                            stack.push(v);
                        }
                        pc = label;
                    } else {
                        f.set_cache(v);
                    }
                }
                0x13f => {
                    let value = match last_aug_operand {
                        Some(mut operand) => self.read_operand(f, words, &mut operand)?,
                        None => Val::null(),
                    };
                    stack.push(value);
                }
                0x140 | 0x141 => {
                    let b = stack.pop().unwrap_or(Val::null());
                    let a = stack.pop().unwrap_or(Val::null());
                    let eq = if let Some(r) = self.call_operator(f, a, "~=", b, depth)? {
                        self.truthy(&r)
                    } else {
                        self.equivalent(f, a, b)
                    };
                    let t = if op == 0x140 { eq } else { !eq };
                    f.flag = t;
                    stack.push(Val::num(if t { 1.0 } else { 0.0 }));
                }
                0x142 => stack.insert(0, f.cache.get()),
                // PushCacheKey / PopCacheKey: as PushCache / PopCache, for cache_key.
                0x15b => stack.insert(0, f.cache_key.get()),
                0x15c => {
                    if !stack.is_empty() {
                        let v = stack.remove(0);
                        f.cache_key.set(v);
                    }
                }
                0x143 => {
                    if !stack.is_empty() {
                        let v = stack.remove(0);
                        f.set_cache(v);
                    }
                }
                // Legacy tan (pre-516 DMBs): the argument is in degrees.
                0x144 => {
                    let x = stack.pop().unwrap_or(Val::null()).as_f32();
                    stack.push(Val::num(f64::from(x).to_radians().tan() as f32));
                }
                // arctan(x) in degrees; a vector gives its angle, any other type 0.
                0x145 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let out = if v.tag == 0x2A {
                        f64::from(v.as_f32()).atan().to_degrees() as f32
                    } else if let Some(vec) = vector_of(self, v) {
                        super::pure::arctan2_degrees(vec.x, vec.y)
                    } else {
                        0.0
                    };
                    stack.push(Val::num(out));
                }
                0x146 => {
                    let y = stack.pop().unwrap_or(Val::null()).as_f32();
                    let x = stack.pop().unwrap_or(Val::null()).as_f32();
                    stack.push(Val::num(super::pure::arctan2_degrees(x, y)));
                }
                0x147 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(if v.tag == 0x28 { 1.0 } else { 0.0 }));
                }
                0x149 => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    f.flag = value.tag == 0x29 && matches!(object_tag(f, value.data), 0x08 | 0x09);
                }
                0x148 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    self.push_generated_text(self.ref_text(v), words, &mut pc, &mut budget, pair && _operands.is_none(), f, stack, &mut temporary_argument);
                }
                0x14e => {
                    let end = stack.pop().unwrap_or(Val::null()).as_f32() as i64;
                    let start = stack.pop().unwrap_or(Val::null()).as_f32() as i64;
                    let tv = stack.pop().unwrap_or(Val::null());
                    // Non-text gives "", as copytext does.
                    let text = if tv.tag == 0x06 { self.string_of(tv.data) } else { String::new() };
                    let chars: Vec<char> = text.chars().collect();
                    let len = chars.len() as i64;
                    // Match the byte-wide CopyText opcode: negative bounds count
                    // backwards from the end, and End=0 means "through the end".
                    let boundary = |position: i64| {
                        if position < 0 { (len + position).max(0) }
                        else { position.saturating_sub(1).max(0).min(len) }
                    };
                    let s0 = boundary(start) as usize;
                    let e0 = if end == 0 { len } else { boundary(end) } as usize;
                    let e0 = e0.max(s0);
                    let out: String = chars[s0..e0].iter().collect();
                    let id = self.alloc_string(out);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x159 => {
                    // num2text(N, Digits, Radix) (dd.exe, tests/probes_diff/numfmt): the
                    // radix must be 2..36 (truncated); the magnitude is truncated and
                    // saturates at 2^32-1; a negative N (even -0.5) keeps its '-'. Digits is
                    // a minimum digit count, zero-padded on the left, or space-padded on
                    // the right when negative.
                    let radix = stack.pop().unwrap_or(Val::null()).as_f32().trunc();
                    let digits = stack.pop().unwrap_or(Val::null()).as_f32() as i64;
                    let n = stack.pop().unwrap_or(Val::null()).as_f32();
                    if !(2.0..=36.0).contains(&radix) {
                        return Err("bad radix".into());
                    }
                    let radix = radix as u64;
                    let mut x = f64::from(n.abs()).trunc().min(f64::from(u32::MAX)) as u64;
                    let mut d = Vec::new();
                    // The generic (non-10, non-16) path writes no digit for a zero
                    // magnitude when the requested width is 0.
                    if !(radix != 10 && radix != 16 && x == 0 && digits == 0) {
                        loop {
                            let r = (x % radix) as u8;
                            d.push(if r < 10 { b'0' + r } else { b'a' + (r - 10) });
                            x /= radix;
                            if x == 0 { break; }
                        }
                        d.reverse();
                    }
                    let mut body = String::from_utf8_lossy(&d).into_owned();
                    let width = digits.unsigned_abs().min(32) as usize;
                    if body.len() < width {
                        let pad = width - body.len();
                        if digits < 0 {
                            body.push_str(&" ".repeat(pad));
                        } else {
                            body.insert_str(0, &"0".repeat(pad));
                        }
                    }
                    let text = if n < 0.0 { format!("-{body}") } else { body };
                    let id = self.alloc_string(text);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x15e => {
                    // MakeGenerator(type, rand, A, B), from /generator/New; no arguments gives null.
                    let argc = *words.get(pc).ok_or("missing generator argument count")? as usize;
                    pc += 1;
                    let start = stack.len().checked_sub(argc).ok_or("missing generator arguments")?;
                    let args = stack.split_off(start);
                    stack.push(if argc == 0 { Val::null() } else { self.make_generator(f, &args)? });
                }
                0x15d => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let tzv = if argc >= 3 { stack.pop().unwrap_or(Val::null()) } else { Val::null() };
                    let fmtv = if argc >= 2 { stack.pop().unwrap_or(Val::null()) } else { Val::null() };
                    let t = stack.pop().unwrap_or(Val::null());
                    let fmt_text = if fmtv.tag == 0x06 { self.string_of(fmtv.data) } else { String::new() };
                    let tz_hours = if argc >= 3 { Some(tzv.as_f32()) } else { None };
                    let out = format_time_text(
                        if fmt_text.is_empty() { None } else { Some(fmt_text.as_str()) },
                        t,
                        tz_hours,
                    );
                    let id = self.alloc_string(out);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x16e => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let text = self.string_of(v.data);
                    let id = self.alloc_string(text.trim().to_string());
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x19 => {
                    // `var/L[n]`: the size is truncated; below 0 the list is null (dd.exe).
                    let n = stack.pop().unwrap_or(Val::null()).as_f32().trunc();
                    if n < 0.0 {
                        stack.push(Val::null());
                        continue;
                    }
                    let n = (n as usize).min(1_000_000);
                    let id = f.push_list(vec![Val::null(); n]);
                    stack.push(Val { tag: 0x28, data: id });
                }
                0x1a => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let items = if let Some(start) = stack.len().checked_sub(argc) {
                        let items = super::lists::Positions::from_slice(&stack[start..]);
                        stack.truncate(start);
                        items
                    } else { pop_arguments(stack, argc).into() };
                    let id = f.lists().create_positions(items, false);
                    stack.push(Val { tag: 0x28, data: id });
                }
                0x21 => {
                    let p = stack.pop().unwrap_or(Val::null()).as_f32();
                    let hit = if p <= 0.0 {
                        false
                    } else if p >= 100.0 {
                        true
                    } else {
                        self.next_f64() * 100.0 < p as f64
                    };
                    stack.push(Val::num(if hit { 1.0 } else { 0.0 }));
                }
                0x23 => {
                    // rand(L, H): convert low first, then convert the 24-bit draw
                    // scaled by (high + 1 - low); both truncate toward zero.
                    let hi = stack.pop().unwrap_or(Val::null()).as_f32();
                    let lo = stack.pop().unwrap_or(Val::null()).as_f32();
                    let r = (self.rng.borrow_mut().next_u32() >> 8) as f32 / 16_777_216.0;
                    let low = trunc_to_i32(lo);
                    let offset = trunc_to_i32(r * ((hi + 1.0) - lo));
                    stack.push(Val::num((low + offset) as f32));
                }
                0x24 => {
                    let raw = stack.pop().unwrap_or(Val::null()).as_f32();
                    // A NaN delay truncates to zero, so this zero-wakes too.
                    let nan = raw.is_nan();
                    // A negative sleep is a backlog check: -5 < n < 0 yields only
                    // when pending timers are more than 500 ms overdue; n <= -5
                    // never yields. This is a separate signal from
                    // `world.tick_usage`: a tick can run past 100% without any
                    // timer being that late.
                    let backlogged = !nan && raw < 0.0 && raw > -5.0 && self.world.backlogged();
                    if raw < 0.0 && !backlogged && !nan {
                        continue;
                    }
                    // A negative or backlogged delay leaves the wake count at
                    // zero, like sleep(0), instead of consuming a full tick.
                    let (d, ticks) = if nan || raw == 0.0 || backlogged {
                        (0.0, 0)
                    } else {
                        let d = raw;
                        (d, wake_ticks_for_delay(d, self.world.tick_lag.get()))
                    };
                    let wake = self.now.get() + ticks;
                    self.audit_master_sleep(here, d, wake);
                    self.pending.borrow_mut().push(TaskState {
                        frames: vec![Cont {
                            code: CodeRef::capture(self, f.proc_index, words),
                            pc,
                            stack: stack.clone(),
                            f: f.parked(),
                            proc: self.exec.cur_proc.get(),
                            action: ResumeAction::None, hook: None, stat_cycle: None,
                        }],
                        wake,
                        winget: None,
                        prompt: None,
                    });
                    return Ok(Outcome::Yielded);
                }
                0x25 => {
                    let parent = *words.get(pc).ok_or("missing spawn destination")? as usize;
                    pc += 1;
                    let delay = stack.pop().unwrap_or_else(Val::null).as_f32();
                    let mut spawned = f.clone();
                    vm_count!(spawned_frames);
                    spawned.detached_spawn = true;
                    spawned.profile_wall.set(None);
                    spawned.aug_rhs = Val::null();
                    // A spawned body starts its own loop budget, as a new frame does.
                    spawned.loop_slice = LoopSlice::new(
                        self.procs.get(self.exec.cur_proc.get()).is_some_and(ProcInfo::is_background),
                        self.world.ticker.loop_budget,
                    );
                    // A spawned body is its own thread: the spawner's `try` blocks don't cover it.
                    spawned.tries.clear();
                    if delay < 0.0 {
                        let _caller = super::refcount::ActiveFrame::enter(&self.exec, f);
                        let suspended = self.exec.suspended.replace(false);
                        let outer_tries = self.exec.open_tries.replace(0);
                        let result = self.exec(words, &mut spawned, depth + 1, &mut Vec::new(), pc);
                        self.exec.open_tries.set(outer_tries);
                        self.exec.suspended.set(suspended);
                        if let Err(error) = result {
                            self.report_frame_error(self.exec.cur_proc.get(), &spawned, &error);
                        }
                        super::refcount::release_frame_roots(&spawned);
                    } else {
                        let ticks = wake_ticks_for_delay(delay, self.world.tick_lag.get());
                        self.pending.borrow_mut().push(TaskState {
                            frames: vec![Cont {
                                code: CodeRef::capture(self, f.proc_index, words),
                                pc,
                                stack: Vec::new(),
                                f: spawned,
                                proc: self.exec.cur_proc.get(),
                                action: ResumeAction::None, hook: None, stat_cycle: None,
                            }],
                            wake: self.now.get().saturating_add(ticks),
                            winget: None,
                            prompt: None,
                        });
                    }
                    pc = parent;
                }
                0x28 => {
                    let item = stack.pop().unwrap_or_else(Val::null);
                    stack.push(Val::num(f32::from(self.is_icon(item))));
                }
                0x29 | 0x2a => {
                    let (var, method_receiver) = self.call_operand(f, words, &mut pc);
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let arglist = (argc == u16::MAX as usize).then(|| stack.pop().unwrap_or_else(Val::null));
                    let argv = if arglist.is_some() {
                        CallArgs::from_slice(&[])
                    } else {
                        pop_frame_args(stack, argc)
                    };
                    if let Some(value) = method_receiver {
                        f.set_cache(value);
                    }
                    let native_site = if op == 0x29 && words.get(pc) == Some(&0x116) && pair
                        && self.exec.text_dispatch.get() == super::refcount::TextDispatch::TickCollector {
                        self.world.dyn_strings.borrow_mut().last_join = None;
                        legacy_argument_site(words, pc)
                    } else { None };
                    let r = self.invoke(var, argv, f, depth, arglist, None)?;
                    if let Some((call_pc, after)) = native_site && r.tag == 6
                        && let Some((frame, id, len, proc)) = self.world.dyn_strings.borrow_mut().last_join.take()
                        && frame == f as *const Frame as usize && r.data == id {
                        temporary_argument = Some(TemporaryArgument { call_pc, after, id, len, proc });
                    }
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    // BOTH 0x29 (Call) and 0x2a (CallStatement) leave a result on the
                    // stack. The compiler emits an explicit Pop after a statement call,
                    // so dropping the value here unbalances loops (observed: Master.
                    // Initialize's ForRange underflowed in tgstation.dmb).
                    stack.push(r);
                }
                0x2b => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let argv = pop_arguments(stack, argc);
                    let pv = stack.pop().unwrap_or(Val::null());
                    let mut found = None;
                    if pv.tag == 0x26 {
                        found = Some(pv.data as usize);
                    } else if pv.tag == 0x06 {
                        let path = self.text_to_path(&self.string_of(pv.data));
                        found = (path.tag == 0x26).then_some(path.data as usize);
                    }
                    let r = match found {
                        Some(i) => self.call_frame(i, argv, depth + 1, Val::null(), f)?,
                        None => return Err("bad proc".into()),
                    };
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    stack.push(r);
                }
                0x2c | 0x2d | 0xc9 => {
                    let arglist = (op == 0xc9).then(|| stack.pop().unwrap_or_else(Val::null));
                    let argv = if op == 0x2d {
                        let argc = *words.get(pc).ok_or("missing parent argument count")? as usize;
                        pc += 1;
                        if argc > stack.len() { return Err("missing parent arguments".into()); }
                        pop_frame_args(stack, argc)
                    } else if arglist.is_some() {
                        CallArgs::from_slice(&[])
                    } else {
                        f.forwarded_args()
                    };
                    let cur = self.exec.cur_proc.get();
                    let name = self.proc_paths.get(cur).and_then(|p| p.rsplit('/').next()).unwrap_or("");
                    let mut out = Val::null();
                    let parent_proc = self.parent_proc(cur, name);
                    if let Some(pidx) = parent_proc {
                        let argv = match arglist {
                            Some(list) => self.bind_arglist(pidx, list, f)?.into(),
                            None => argv,
                        };
                        out = self.call_frame_args(pidx, argv, depth + 1, f.src, f)?;
                        if self.exec.suspended.get() {
                            self.suspend_frame(words, pc, stack, f, ResumeAction::PushSetFlag, *del_epoch);
                            return Ok(Outcome::Yielded);
                        }
                        f.flag = self.truthy(&out);
                    } else {
                        // No DM parent: `..()` runs BYOND's built-in proc of the same name.
                        let argv = match arglist {
                            Some(list) => self.positional_items(list).into(),
                            None => argv,
                        };
                        if name == "Del"
                            && f.src.tag == 0x29
                            && f.heap().class_of(f.src.data).is_some_and(|c| !self.class_is_client(c))
                        {
                            // Built-in /datum/Del or /atom/Del: destroy `src` now (for
                            // both explicit `del()` and GC soft-del overrides). Turfs
                            // replace in place via `delete_turf` after `Del()` returns.
                            self.world.ref_counts.borrow_mut().native_del(f.src);
                            self.finish_delete(f, f.src, depth)?;
                            f.flag = false;
                        } else if name == "New" && let Some(v) = self.image_builtin_new(f.src, &argv, f) {
                            out = v?;
                            f.flag = false;
                        } else if let Some(result) = self.world_builtin(name, f.src, &argv, f) {
                            out = result?;
                            if name == "Reboot" && f.src == WORLD {
                                return Ok(Outcome::Done(f.dot));
                            }
                            if self.exec.suspended.get() {
                                self.suspend_frame(words, pc, stack, f, ResumeAction::PushSetFlag, *del_epoch);
                                return Ok(Outcome::Yielded);
                            }
                            f.flag = self.truthy(&out);
                        } else if let Some(result) = self.client_builtin(name, f.src, &argv, f, depth) {
                            out = result?;
                            if self.exec.suspended.get() {
                                self.suspend_frame(words, pc, stack, f, ResumeAction::PushSetFlag, *del_epoch);
                                return Ok(Outcome::Yielded);
                            }
                            f.flag = self.truthy(&out);
                        } else if let Some(result) = self.savefile_datum_builtin(name, f.src, &argv, f, depth) {
                            out = result?;
                            f.flag = self.truthy(&out);
                        } else if let Some(result) = self.atom_builtin(name, f.src, &argv, f, depth) {
                            out = result?;
                            if self.exec.suspended.get() {
                                self.suspend_frame(words, pc, stack, f, ResumeAction::PushSetFlag, *del_epoch);
                                return Ok(Outcome::Yielded);
                            }
                            f.flag = self.truthy(&out);
                        } else {
                            self.unresolved_parent_call(f, name);
                            if self.debug.parent {
                                let path = self.proc_paths.get(cur).map_or("<unknown>", String::as_str);
                                eprintln!("[noparent] {path}");
                            }
                        }
                    }
                    stack.push(out);
                }
                0x30 => {
                    let (argc, pid) = if let Some(Operands::GlobalCall { argc, proc }) = instruction.map(|i| i.operands) {
                        pc += 2;
                        (argc as usize, proc as usize)
                    } else {
                        let argc = *words.get(pc).unwrap_or(&0) as usize;
                        let pid = *words.get(pc + 1).unwrap_or(&0) as usize;
                        pc += 2;
                        (argc, pid)
                    };
                    let argv = pop_frame_args(stack, argc);
                    let r = self.call_frame_args(pid, argv, depth + 1, Val::null(), f)?;
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    stack.push(r);
                }
                0x33 => {
                    if let Some(site) = fields.and_then(|sites| sites.at(words, here)) {
                        pc = site.next;
                        stack.push(site.read(self, f)?);
                        continue;
                    }
                    let v = match instruction {
                        Some(Instruction { operands: Operands::Variable(slot), next, .. }) => {
                            pc = next as usize;
                            self.read_var(f, &slot.var())?
                        }
                        Some(Instruction { operands: Operands::Member(base, field), next, .. }) if f.world.region_profile.is_none() => {
                            pc = next as usize;
                            self.read_member(f, &base.var(), &Var::Field(field))?
                        }
                        _ => self.read_operand(f, words, &mut pc)?,
                    };
                    stack.push(v);
                }
                0x34 | 0x35 => {
                    last_aug_operand = Some(pc);
                    let v = stack.pop().unwrap_or(Val::null());
                    if let Some(site) = fields.and_then(|sites| sites.at(words, here)) {
                        pc = site.next;
                        site.write(self, f, v, depth)?;
                        if op == 0x35 { stack.push(v); }
                        continue;
                    }
                    let var = if let Some(Instruction { next, operands: Operands::Variable(slot), .. }) = instruction {
                        pc = next as usize;
                        slot.var()
                    } else if let Some((base, member)) = self.frame_member_operand(f, words, &mut pc) {
                        self.write_receiver(f, base, &member)?;
                        member
                    } else { decode_var(words, &mut pc) };
                    self.assign(f, var, v, depth)?;
                    if op == 0x35 {
                        stack.push(v);
                    }
                }
                0x36 => stack.push(Val::num(if f.flag { 1.0 } else { 0.0 })),
                0x3e | 0x3f | 0x40 | 0x41 | 0x42 | 0x6a => {
                    let b = stack.pop().unwrap_or(Val::null());
                    let a = stack.pop().unwrap_or(Val::null());
                    if (matches!(op, 0x3e..=0x40) || (op == 0x41 && b.as_f32() != 0.0))
                        && a.tag == 0x2a && b.tag == 0x2a {
                        let (x, y) = (a.as_f32(), b.as_f32());
                        stack.push(Val::num(match op { 0x3e => x + y, 0x3f => x - y, 0x40 => x * y, _ => x / y }));
                        continue;
                    }
                    let symbol = match op { 0x3e => "+", 0x3f => "-", 0x40 => "*", 0x41 => "/", 0x42 => "%", _ => "**" };
                    if let Some(result) = self.call_operator(f, a, symbol, b, depth)? {
                        stack.push(result);
                        continue;
                    }
                    if let Some(rule) = self.arith_rule(symbol, a, b) {
                        if let Some(error) = self.arith_error(f, symbol, a, b, &rule) {
                            return Err(error);
                        }
                        if let super::arith::Arith::Value(v) = rule {
                            stack.push(v);
                            continue;
                        }
                    }
                    if (a.tag == 0x29 || b.tag == 0x29)
                        && let Some(result) = self.matrix_arith(f, symbol, a, b)
                    {
                        stack.push(result?);
                        continue;
                    }
                    if op == 0x3f && a.tag == 0x28 {
                        let id = if f.world.vars_proxies.borrow().contains_key(&a.data) || f.atom_contents_len(a.data).is_some()
                            || a == WORLD_CONTENTS
                        {
                            f.push_list(f.list_items(a.data))
                        } else {
                            f.lists().copy(a.data, None)
                        };
                        stack.push(self.dm_sub_inplace(f, Val { tag: 0x28, data: id }, b));
                        continue;
                    }
                    if op == 0x3e {
                        let sum = self.vector_arith("+", a, b).unwrap_or_else(|| self.dm_add(f, a, b));
                        stack.push(sum);
                        continue;
                    }
                    let list_op = op == 0x3f && (a.tag == 0x28 || b.tag == 0x28);
                    let r = if list_op {
                        let a_items = if a.tag == 0x28 {
                            self.positional_items(a)
                        } else {
                            vec![a]
                        };
                        let out: Vec<Val> = if op == 0x3e {
                            let mut out = a_items;
                            if b.tag == 0x28 {
                                out.extend(
                                    self.positional_items(b),
                                );
                            } else {
                                out.push(b);
                            }
                            out
                        } else {
                            let rm = if b.tag == 0x28 {
                                self.positional_items(b)
                            } else {
                                vec![b]
                            };
                            a_items.into_iter().filter(|x| !rm.iter().any(|r| val_eq(x, r))).collect()
                        };
                        let id = f.push_list(out);
                        Val { tag: 0x28, data: id }
                    } else if a.tag == VEC_TAG || b.tag == VEC_TAG {
                        let symbol = match op { 0x3e => "+", 0x3f => "-", 0x40 => "*", 0x41 => "/", _ => "" };
                        match self.vector_arith(symbol, a, b) {
                            Some(result) => {
                                stack.push(result);
                                continue;
                            }
                            None => {
                                let (x, y) = (a.as_f32(), b.as_f32());
                                Val::num(match op {
                                    0x3f => x - y,
                                    0x40 => x * y,
                                    0x41 => x / y,
                                    0x42 => int_mod(x, y).as_f32(),
                                    _ => x.powf(y),
                                })
                            }
                        }
                    } else if op == 0x3e {
                        self.dm_add(f, a, b)
                    } else {
                        let (x, y) = (a.as_f32(), b.as_f32());
                        Val::num(match op {
                            0x3f => x - y,
                            0x40 => x * y,
                            0x41 => x / y,
                            0x42 => int_mod(x, y).as_f32(),
                            _ => x.powf(y),
                        })
                    };
                    stack.push(r);
                }
                0x13 | 0x14 | 0x15 | 0x16 | 0x17 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let ok = if v.tag == 0x29 {
                        let kind = f.heap().kind_of(v.data);
                        match op {
                            // isloc(): mob, obj, turf or area only (DM reference).
                            0x13 => matches!(kind, 0x08..=0x0B),
                            0x14 => kind == 0x08,
                            0x15 => kind == 0x09,
                            0x16 => kind == 0x0B,
                            _ => kind == 0x0A,
                        }
                    } else {
                        false
                    };
                    f.flag = ok;
                }
                0x79 => {
                    // PickSwitch: count, then (threshold, label) pairs, then default label.
                    let count = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let mut table: Vec<(u32, u32)> = Vec::with_capacity(count.min(4096));
                    for _ in 0..count {
                        let thr = *words.get(pc).unwrap_or(&0);
                        let lbl = *words.get(pc + 1).unwrap_or(&0);
                        pc += 2;
                        table.push((thr, lbl));
                    }
                    let default = *words.get(pc).unwrap_or(&0) as usize;
                    // dd.exe rolls the low 16 bits of the next 32-bit output.
                    let roll = self.rng.borrow_mut().next_u32() & 0xFFFF;
                    let mut dest = default;
                    for (thr, lbl) in table {
                        // dd.exe takes the first row whose threshold is >= the draw.
                        if roll <= thr {
                            dest = lbl as usize;
                            break;
                        }
                    }
                    pc = dest;
                }
                0x97 => {
                    let container = stack.pop().unwrap_or_else(Val::null);
                    let kind = stack.pop().unwrap_or_else(Val::null);
                    let found = self.locate_type(f, stack, kind, container);
                    if let Some(p) = &f.world.region_profile { p.object(f, found, false, "locate"); }
                    stack.push(found);
                }
                0x128 => {
                    let args = stack.pop().unwrap_or_else(Val::null);
                    let result = self.animate_op(f, args, depth);
                    // A compiler-built argument list is often the last holder
                    // of the preceding target. Its operand just left the stack.
                    super::refcount::dropped_local(f, args);
                    result?;
                    stack.push(Val::null());
                }
                0x14a => {
                    let high = stack.pop().unwrap_or(Val::null()).as_f32();
                    let low = stack.pop().unwrap_or(Val::null()).as_f32();
                    let value = stack.pop().unwrap_or(Val::null());
                    let (lo, hi) = if low > high { (high, low) } else { (low, high) };
                    // A list has every element clamped in place and is itself the result.
                    if value.tag == 0x28 {
                        let lists = f.lists();
                        for (i, item) in lists.items(value.data).into_iter().enumerate() {
                            lists.set_at(value.data, i, Val::num(item.as_f32().max(lo).min(hi)));
                        }
                        stack.push(value);
                    } else {
                        stack.push(Val::num(value.as_f32().max(lo).min(hi)));
                    }
                }
                0x173 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let x = self.pow_operand(f, v, 2.0, depth)?;
                    stack.push(x.map_or_else(|| Val::num(v.as_f32() * v.as_f32()), |r| r));
                }
                0x169 => {
                    let v = stack.pop().unwrap_or_else(Val::null);
                    stack.push(self.map_components(v, f32::ceil));
                }
                // Sin2 / Cos2: sin() and cos() as DM 516 compiles them.
                0x182 | 0x183 => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    stack.push(Val::num(super::pure::trig_degrees(value, op == 0x183)));
                }
                0x184 => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    stack.push(Val::num(super::pure::tan_degrees(value)));
                }
                0x186 => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    stack.push(Val::num(super::pure::sign(value)));
                }
                // a %% b: like %, without truncating the operands (an exact fmod).
                0x176 => {
                    let b = stack.pop().unwrap_or_else(Val::null);
                    let a = stack.pop().unwrap_or_else(Val::null);
                    if let Some(r) = self.call_operator(f, a, "%%", b, depth)? {
                        stack.push(r);
                        continue;
                    }
                    if let Some(rule) = self.arith_rule("%%", a, b) {
                        if let Some(error) = self.arith_error(f, "%%", a, b, &rule) {
                            return Err(error);
                        }
                        if let super::arith::Arith::Value(v) = rule {
                            stack.push(v);
                            continue;
                        }
                    }
                    let r = a.as_f32() % b.as_f32();
                    stack.push(Val::num(if r.is_nan() { super::pure::DEFAULT_NAN } else { r }));
                }
                // text2num(text, radix)
                0x158 => {
                    let radix_v = stack.pop().unwrap_or_else(Val::null);
                    let text_v = stack.pop().unwrap_or_else(Val::null);
                    // A number comes back as it is, before the radix is looked at.
                    if text_v.tag == 0x2A {
                        stack.push(text_v);
                        continue;
                    }
                    let radix = radix_v.as_f32().trunc();
                    if radix_v.tag != 0x2A || !(2.0..=36.0).contains(&radix) {
                        return Err("invalid radix".into());
                    }
                    let out = match text_v.tag {
                        0x06 => super::pure::text2num_radix(&self.string_of(text_v.data), radix as u32)
                            .map_or_else(Val::null, Val::num),
                        _ => Val::null(),
                    };
                    stack.push(out);
                }
                // spantext(Haystack, Needles, Start) / spantext_char(...)
                // nonspantext / nonspantext_char: the same with the test inverted.
                0x134 | 0x155 | 0x135 | 0x156 => {
                    let start = stack.pop().unwrap_or_else(Val::null).as_f32() as i64;
                    let needles = stack.pop().unwrap_or_else(Val::null);
                    let text = stack.pop().unwrap_or_else(Val::null);
                    let n = if text.tag == 0x06 && needles.tag == 0x06 {
                        let (text, needles) = (self.string_of(text.data), self.string_of(needles.data));
                        let invert = matches!(op, 0x135 | 0x156);
                        if matches!(op, 0x134 | 0x135) {
                            super::pure::spantext(&text, &needles, start, invert)
                        } else {
                            super::pure::spantext_char(&text, &needles, start, invert)
                        }
                    } else {
                        0
                    };
                    stack.push(Val::num(n as f32));
                }
                0x14b => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let digest = match v.tag {
                        0x06 => Some(Self::sha1_text(self.string_of(v.data).as_bytes())),
                        0x0c => self.icon_store.digest_resource(v.data, Self::sha1_text),
                        0x27 | PIXELS => self.file_bytes(v).map(|bytes| Self::sha1_text(&bytes)),
                        _ => None,
                    };
                    stack.push(digest.map_or_else(Val::null, |text| Val { tag: 0x06, data: self.alloc_string(text) }));
                }
                0x189 => {
                    let list = stack.pop().unwrap_or_else(Val::null);
                    stack.push(Val::num(super::pure::values_fold(&f.lists(), list, true)));
                }
                0x18a => {
                    let b = stack.pop().unwrap_or_else(Val::null);
                    let a = stack.pop().unwrap_or_else(Val::null);
                    stack.push(Val::num(super::pure::values_dot(&f.lists(), a, b)));
                }
                // values_cut_under / values_cut_over (L, limit, inclusive)
                0x18b | 0x18c => {
                    // `inclusive` is truncated to an integer: 0.5 is not inclusive.
                    let inclusive = stack.pop().unwrap_or_else(Val::null).as_f32().trunc() != 0.0;
                    let limit = stack.pop().unwrap_or_else(Val::null);
                    let list = stack.pop().unwrap_or_else(Val::null);
                    let n = super::pure::values_cut(&f.lists(), list, limit, inclusive, op == 0x18c);
                    stack.push(Val::num(n as f32));
                }
                0xa8 => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    if value.tag == 0x06 {
                        let key = super::text::ckey(&self.string_of(value.data));
                        stack.push(Val { tag: 0x06, data: self.alloc_string(key) });
                    } else {
                        stack.push(Val::null());
                    }
                }
                0xb9 => {
                    // ckeyEx(): strip punctuation and space but keep case, and
                    // keep '-' and '_'. Unlike ckey() it does not lowercase.
                    let value = stack.pop().unwrap_or_else(Val::null);
                    if value.tag == 0x06 {
                        let raw = self.string_of(value.data);
                        let key: String = raw
                            .chars()
                            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '@'))
                            .collect();
                        stack.push(Val { tag: 0x06, data: self.alloc_string(key) });
                    } else {
                        stack.push(Val::null());
                    }
                }
                0xbe => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let t = self.render_val(&v);
                    let esc = t
                        .replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;")
                        .replace('"', "&quot;")
                        .replace('\'', "&#39;");
                    let id = self.alloc_string(esc);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0xbf => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    let text = self.render_val(&value);
                    let decoded = super::text::html_decode(&text);
                    stack.push(Val { tag: 0x06, data: self.alloc_string(decoded) });
                }
                0x107 => {
                    // url_encode(text, format=0). In query mode (0) a space is
                    // '+'; in full-URL mode (1) it is '%20' and the characters
                    // that are legal in a URL stay literal.
                    let format = stack.pop().unwrap_or_else(Val::null).as_f32() as i64;
                    let value = stack.pop().unwrap_or_else(Val::null);
                    let text = self.render_val(&value);
                    let out = super::text::url_encode(&text, format != 0);
                    stack.push(Val { tag: 0x06, data: self.alloc_string(out) });
                }
                0x108 => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    let text = self.render_val(&value);
                    let out = super::text::url_decode(&text);
                    stack.push(Val { tag: 0x06, data: self.alloc_string(out) });
                }
                0x98 => {
                    // shell(): null when the process could not be started,
                    // otherwise the child's exit code. dd.exe starts the
                    // executable directly (a missing program is null, not a
                    // shell's 9009); TG passes `cmd /c` explicitly. Only trusted
                    // mode allows it. The whole VM waits for the command, where
                    // dd.exe sleeps only the calling proc.
                    let command = stack.pop().unwrap_or_else(Val::null);
                    if !super::security::trusted() {
                        return Err(super::security::SHELL_VIOLATION.into());
                    }
                    let text = self.render_val(&command);
                    let code = shell_command(&text)
                        .and_then(|mut command| command.status().ok())
                        .and_then(|status| status.code());
                    stack.push(code.map_or_else(Val::null, |code| Val::num(code as f32)));
                }
                0xd9 => {
                    // shell() with no arguments: whether shell() is allowed.
                    stack.push(Val::num(f32::from(super::security::trusted())));
                }
                0x99 => {
                    let file = stack.pop().unwrap_or(Val::null());
                    let text = stack.pop().unwrap_or(Val::null());
                    let t = self.render_val(&text);
                    let path = self.render_val(&file);
                    let full = if path.starts_with('/') {
                        path.clone()
                    } else {
                        format!("{}/{}", self.base_dir, path)
                    };
                    // dd.exe creates missing directories (probe `worldfix`), and
                    // appends with CRLF line ends and a trailing CRLF.
                    if let Some(parent) = std::path::Path::new(&full).parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let written = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&full)
                        .and_then(|mut fh| std::io::Write::write_all(&mut fh, &super::builtins::disk_text(&t)));
                    if self.boot_progress.is_some() && let Err(error) = &written {
                        eprintln!("BOOT-IO text2file {full:?}: {error}");
                    }
                    stack.push(Val::num(f32::from(written.is_ok())));
                }
                0x17e => {
                    let var = decode_var(words, &mut pc);
                    // IterNext pushed a value only for a list iterated by key and value.
                    let paired = f.iters.last().is_some_and(|it| it.kind == 20);
                    let v = if paired { stack.pop().unwrap_or(Val::null()) } else { Val::null() };
                    let flag = f.flag;
                    self.assign(f, var, v, depth)?;
                    f.flag = flag;
                }
                0x1b..=0x1e | 0x59 | 0xad => {
                    let b = stack.pop().unwrap_or(Val::null());
                    let a = stack.pop().unwrap_or(Val::null());
                    let outer = matches!(op, 0x1c | 0x1e | 0xad);
                    let visible = matches!(op, 0x1b..=0x1e);
                    let items = self.dm_range_items(f, a, b, outer, visible)?;
                    if let Some(p) = &f.world.region_profile { for &v in &items { p.object(f, v, false, "view/range"); } }
                    let id = f.push_list(items);
                    stack.push(Val { tag: 0x28, data: id });
                }
                // bounds(...) / obounds(...): atoms in a box around a reference.
                // The compiler pushes the argument count. With one or two
                // arguments these are a range() shaped box; the absolute
                // (x, y, width, height, z) form is the same thing with the
                // reference replaced by coordinates.
                0x11b | 0x11c => {
                    let argc = *words.get(pc).ok_or("missing bounds argument count")? as usize;
                    pc += 1;
                    let start = stack.len().checked_sub(argc).ok_or("missing bounds arguments")?;
                    let args: Vec<Val> = stack.split_off(start);
                    let outer = op == 0x11c;
                    let items = self.bounds_items(f, &args, outer)?;
                    let id = f.push_list(items);
                    stack.push(Val { tag: 0x28, data: id });
                }
                0x11d => {
                    // bounds_dist(ref, target): the pixel-ish gap between two
                    // atoms' bounding boxes. Our atoms are one tile, so this is
                    // the same metric as get_dist scaled to 0 when they touch.
                    let target = stack.pop().unwrap_or(Val::null());
                    let reference = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(self.bounds_distance(f, reference, target)?));
                }
                // viewers/oviewers/hearers/ohearers(depth, center): the mobs that
                // can see (or hear) the centre, rather than what it can see. Built
                // from the same range so the size and bounds rules match view().
                0xe5..=0xe8 => {
                    let center = stack.pop().unwrap_or(Val::null());
                    let depth = stack.pop().unwrap_or(Val::null());
                    let outer = matches!(op, 0xe6 | 0xe8);
                    let hearers = matches!(op, 0xe7 | 0xe8);
                    self.clear_range_members();
                    let mobs = self.viewers_of(f, depth, center, outer, hearers)?;
                    if let Some(p) = &f.world.region_profile { for &v in &mobs { p.object(f, v, false, "viewers/hearers"); } }
                    let id = f.push_list(mobs);
                    stack.push(Val { tag: 0x28, data: id });
                }
                0xdd | 0x114 => {                    if op == 0x114 {
                        stack.pop().ok_or("missing icon_states mode")?;
                    }
                    let icon = stack.pop().unwrap_or_else(Val::null);
                    let states = self.icon_states(icon)?;
                    stack.push(Val { tag: 0x28, data: f.push_list(states) });
                }
                0xde | 0x115 => {
                    let argc = *words.get(pc).ok_or("missing icon argument count")? as usize;
                    pc += 1;
                    let start = stack.len().checked_sub(argc).ok_or("missing icon arguments")?;
                    let args = stack.split_off(start);
                    let value = if op == 0xde { self.icon_new(&args)? } else { self.icon_pixel(&args)? };
                    stack.push(value);
                }
                0x106 | 0x110 => {
                    let count = *words.get(pc).ok_or("missing icon argument count")? as usize;
                    pc += 1;
                    let var = decode_var(words, &mut pc);
                    let count = count + usize::from(op == 0x110);
                    let start = stack.len().checked_sub(count).ok_or("missing icon arguments")?;
                    let args = stack.split_off(start);
                    let start = self.icon_store.icons.borrow().len();
                    let transformed = if op == 0x106 {
                        self.insert_icon(&args)?
                    } else {
                        self.map_icon_colors(&args)?
                    };
                    let base = args.first().copied().unwrap_or_else(Val::null);
                    // stddef's Insert and MapColors discard the result after the write.
                    // Only that continuation makes the fresh result slot private.
                    if words.get(pc) == Some(&0x51) {
                        let assigned = self.icon_in_place_since(base, transformed, start);
                        self.assign(f, var, assigned, depth)?;
                        stack.push(Val::null());
                    } else {
                        self.assign(f, var, self.icon_in_place(base, transformed), depth)?;
                        stack.push(transformed);
                    }
                }
                0xe3 | 0x111 | 0x112 => {
                    let temporary_start = self.icon_store.icons.borrow().len();
                    let var = decode_var(words, &mut pc);
                    let mut integer = || stack.pop().unwrap_or_else(Val::null).as_f32() as i32;
                    let (base, transformed) = match op {
                        0xe3 => {
                            let wrap = integer() != 0;
                            let amount = integer();
                            let direction = integer();
                            let base = self.read_var(f, &var)?;
                            (base, self.shift_icon(base, direction, amount, wrap)?)
                        }
                        0x111 => {
                            let height = integer();
                            let width = integer();
                            let base = stack.pop().unwrap_or_else(Val::null);
                            (base, self.scale_icon(base, width, height)?)
                        }
                        _ => {
                            let y2 = integer();
                            let x2 = integer();
                            let y1 = integer();
                            let x1 = integer();
                            let base = stack.pop().unwrap_or_else(Val::null);
                            (base, self.crop_icon(base, [x1, y1, x2, y2])?)
                        }
                    };
                    let transformed = self.icon_in_place_since(base, transformed, temporary_start);
                    self.assign(f, var, transformed, depth)?;
                    if op != 0xe3 {
                        stack.push(transformed);
                    }
                }
                0xdf | 0xe2 => {
                    let temporary_start = self.icon_store.icons.borrow().len();
                    // TurnOrFlipIcon (mode 5 turn, 9 antialiased turn, 6 flip) and
                    // SwapColor on the icon in a variable (/icon/proc/Turn, Flip, SwapColor).
                    let mode = if op == 0xdf {
                        let mode = *words.get(pc).ok_or("missing TurnOrFlipIcon mode")?;
                        pc += 1;
                        mode
                    } else {
                        0
                    };
                    let var = decode_var(words, &mut pc);
                    let icon = self.read_var(f, &var)?;
                    let transformed = if op == 0xe2 {
                        let new = stack.pop().unwrap_or_else(Val::null);
                        let old = stack.pop().unwrap_or_else(Val::null);
                        self.swap_icon_color(icon, old, new)?
                    } else {
                        let arg = stack.pop().unwrap_or_else(Val::null);
                        match mode {
                            5 | 9 => self.turn_icon_mode(f, icon, arg, mode == 9)?,
                            6 => self.flip_icon(icon, arg.as_f32() as i32)?,
                            _ => return Err(format!("unknown TurnOrFlipIcon mode {mode}")),
                        }
                    };
                    self.assign(f, var, self.icon_in_place_since(icon, transformed, temporary_start), depth)?;
                }
                0x119 => {
                    let temporary_start = self.icon_store.icons.borrow().len();
                    let var = decode_var(words, &mut pc);
                    let y = stack.pop().unwrap_or_else(Val::null);
                    let x = stack.pop().unwrap_or_else(Val::null);
                    let mode = stack.pop().unwrap_or_else(Val::null);
                    let source = stack.pop().unwrap_or_else(Val::null);
                    let base = self.read_var(f, &var)?;
                    let blended = self.icon_blend(base, source, mode, x, y)?;
                    self.assign(f, var, self.icon_in_place_since(base, blended, temporary_start), depth)?;
                }
                // icon.DrawBox(rgb, x1, y1, x2, y2) on the icon in a variable (OPCODES 0x105).
                0x105 => {
                    let temporary_start = self.icon_store.icons.borrow().len();
                    let var = decode_var(words, &mut pc);
                    let mut pop = || stack.pop().unwrap_or_else(Val::null);
                    let (y2, x2, y1, x1, color) = (pop(), pop(), pop(), pop(), pop());
                    let base = self.read_var(f, &var)?;
                    let drawn = self.draw_box(base, color, [x1, y1, x2, y2])?;
                    self.assign(f, var, self.icon_in_place_since(base, drawn, temporary_start), depth)?;
                }
                // icon.Blend(other, function) at 1,1 (OPCODES 0x0e0).
                0xe0 => {
                    let temporary_start = self.icon_store.icons.borrow().len();
                    let var = decode_var(words, &mut pc);
                    let mode = stack.pop().unwrap_or_else(Val::null);
                    let source = stack.pop().unwrap_or_else(Val::null);
                    let base = self.read_var(f, &var)?;
                    let blended = self.icon_blend(base, source, mode, Val::num(1.0), Val::num(1.0))?;
                    self.assign(f, var, self.icon_in_place_since(base, blended, temporary_start), depth)?;
                }
                // icon.SetIntensity(r, g, b) (OPCODES 0x0e1).
                0xe1 => {
                    let temporary_start = self.icon_store.icons.borrow().len();
                    let var = decode_var(words, &mut pc);
                    let mut pop = || stack.pop().unwrap_or_else(Val::null);
                    let (b, g, r) = (pop(), pop(), pop());
                    let base = self.read_var(f, &var)?;
                    let scaled = self.set_intensity(base, r, g, b)?;
                    self.assign(f, var, self.icon_in_place_since(base, scaled, temporary_start), depth)?;
                }
                0x11a => {
                    let axis = stack.pop().unwrap_or_else(Val::null);
                    let icon = stack.pop().unwrap_or_else(Val::null);
                    stack.push(self.icon_size(icon, axis)?);
                }
                0xac => {
                    let path = stack.pop().unwrap_or(Val::null());
                    let id = f.push_list(self.flist(path)?);
                    stack.push(Val { tag: 0x28, data: id });
                }
                0xae => {
                    if let Some(top) = stack.last_mut() {
                        if top.tag == 0x28 {
                            let lists = f.lists();
                            if !lists.is_live(top.data) && !lists.is_dead(top.data) {
                                return Err(format!("invalid list {} in CopyList", top.data));
                            }
                            top.data = lists.copy(top.data, None);
                        }
                    }
                }
                // `Index` (0xB0) is the pre-516 way to subscript: `F["key"]` on a
                // savefile yields that entry, and `L[i]` is a list lookup.
                // dm.exe 516 still emits it for a savefile subscript, which is
                // what TG's icon2base64() and get_dummy_savefile() use.
                0xb0 => {
                    let index = stack.pop().unwrap_or(Val::null());
                    let container = stack.pop().unwrap_or(Val::null());
                    self.check_gc_read(f, container);
                    let value = self.index_value(f, container, index);
                    self.check_gc_read(f, value);
                    if self.is_savefile(container) {
                        let key = self.render_val(&index);
                        *self.exec.last_savefile_slot.borrow_mut() =
                            Some((container.data, key, f as *const Frame as usize, stack.len()));
                    }
                    stack.push(value);
                }
                0x1f | 0x20 => {
                    let b = stack.pop().unwrap_or(Val::null());
                    let a = stack.pop().unwrap_or(Val::null());
                    let items = self.block_items(f, a, b);
                    if let Some(p) = &f.world.region_profile { for &v in &items { p.object(f, v, false, "block"); } }
                    let id = f.push_list(items);
                    stack.push(Val { tag: 0x28, data: id });
                }
                0x170 | 0x171 => {
                    let (a, b) = pop_block_coords(stack);
                    let items = self.block_coords(a, b);
                    if let Some(p) = &f.world.region_profile { for &v in &items { p.object(f, v, false, "block"); } }
                    let id = f.push_list(items);
                    stack.push(Val { tag: 0x28, data: id });
                }
                0x5a => {
                    // A built-in call is a GC safe point. `locate()` here lets
                    // values dropped earlier in the proc run `Del()` before the
                    // return string is built (probe T4).
                    self.settle_zero_queue_in_frame(f, stack);
                    let z = stack.pop().unwrap_or(Val::null()).as_f32() as i32;
                    let y = stack.pop().unwrap_or(Val::null()).as_f32() as i32;
                    let x = stack.pop().unwrap_or(Val::null()).as_f32() as i32;
                    let out = self
                        .turf_at(x, y, z)
                        .map(|t| Val { tag: 0x29, data: t })
                        .unwrap_or(Val::null());
                    if let Some(p) = &f.world.region_profile { p.object(f, out, false, "locate(x,y,z)"); }
                    stack.push(out);
                }
                // step() and walk() built-ins and their *Speed forms (0x11e..0x127
                // mirror 0x86..0x8f with a trailing Speed). Operands: step(Ref, Dir),
                // step_to(Ref, Trg, Min), step_away(Ref, Trg, Max),
                // step_towards(Ref, Trg), step_rand(Ref); each walk* takes the same
                // plus Lag. A step sets the flag (the call site reads it with
                // GetFlag); a walk pushes nothing. Speed is in pixels and does not
                // change a tile move.
                0x86..=0x8f | 0x11e..=0x127 => {
                    let base = if op >= 0x11e { op - 0x11e + 0x86 } else { op };
                    let speed_arg = if op >= 0x11e {
                        stack.pop().unwrap_or_else(Val::null)
                    } else {
                        Val::null()
                    };
                    let is_walk = base >= 0x8b;
                    let lag = if is_walk { stack.pop().unwrap_or_else(Val::null) } else { Val::null() };
                    let kind = if is_walk { base - 5 } else { base };
                    let mut pop = || stack.pop().unwrap_or(Val::null());
                    let (from, target, extra) = match kind {
                        0x86 | 0x89 => {
                            let target = pop();
                            (pop(), target, Val::null())
                        }
                        0x87 | 0x88 => {
                            let extra = pop();
                            let target = pop();
                            (pop(), target, extra)
                        }
                        _ => (pop(), Val::null(), Val::null()),
                    };
                    if is_walk {
                        self.start_walk(f, from, kind, target, extra, lag);
                        continue;
                    }
                    f.flag = false;
                    if from.tag != 0x29 || !matches!(object_tag(f, from.data), 0x08 | 0x09) {
                        continue;
                    }
                    let tw = i32::from(f.world.tile_w).max(1);
                    let th = i32::from(f.world.tile_h).max(1);
                    let cur_sx = if f.world.step_x_id != 0xFFFF {
                        f.heap().get(from.data, f.world.step_x_id).filter(|v| v.tag == 0x2A).map_or(0, |v| v.as_f32() as i32)
                    } else { 0 };
                    let cur_sy = if f.world.step_y_id != 0xFFFF {
                        f.heap().get(from.data, f.world.step_y_id).filter(|v| v.tag == 0x2A).map_or(0, |v| v.as_f32() as i32)
                    } else { 0 };
                    let own_step = self.field_by_name(from, "step_size")
                        .filter(|v| v.tag == 0x2A && v.as_f32() > 0.0)
                        .map_or(tw, |v| v.as_f32() as i32);
                    // A mover whose step is one whole tile and that sits on a tile boundary moves by
                    // tiles, and DD ignores Speed for it: `step(M, NORTH, 4)` and `step(M, NORTH, 64)`
                    // both move one tile. Speed replaces step_size only for a pixel mover.
                    let pixel_mover = cur_sx != 0 || cur_sy != 0 || own_step != tw;
                    let step_dist = if pixel_mover && speed_arg.tag == 0x2A && speed_arg.as_f32() > 0.0 {
                        speed_arg.as_f32() as i32
                    } else {
                        own_step
                    };
                    let move_args = if pixel_mover {
                        let Some(anchor) = atom_turf(f, from.data) else { continue };
                        let Some((tx, ty, tz)) = f.world.grid.borrow().positions.coords(anchor) else { continue };
                        let dir_i32 = if kind == 0x86 {
                            target.as_f32() as i32
                        } else if let Some((_, d)) = self.step_destination(f, from, kind, target, extra) {
                            d as i32
                        } else {
                            continue;
                        };
                        let (dx, dy, dz) = dir_delta(dir_i32);
                        if dx == 0 && dy == 0 && dz == 0 {
                            continue;
                        }
                        let new_sx = cur_sx + dx * step_dist;
                        let new_sy = cur_sy + dy * step_dist;
                        let tx2 = tx + new_sx.div_euclid(tw);
                        let ty2 = ty + new_sy.div_euclid(th);
                        let tz2 = tz + dz;
                        let Some(dest) = self.turf_at(tx2, ty2, tz2) else { continue };
                        vec![
                            Val::object(dest),
                            Val::num(dir_i32 as f32),
                            Val::num(new_sx.rem_euclid(tw) as f32),
                            Val::num(new_sy.rem_euclid(th) as f32),
                        ]
                    } else {
                        let Some((dest, dir)) = self.step_destination(f, from, kind, target, extra) else { continue };
                        vec![dest, Val::num(dir)]
                    };
                    // Moves go through the Move proc, so overrides and the built-in
                    // Enter/Exit/Cross checks all run (checked against dd.exe).
                    let moved = self.call_hook(from, "Move", move_args, f, depth)?;
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Discard, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    f.flag = self.truthy(&moved);
                }
                0x90 => {
                    let dir = stack.pop().unwrap_or(Val::null()).as_f32() as i32;
                    let rf = stack.pop().unwrap_or(Val::null());
                    stack.push(self.step_dir(f, rf, dir));
                }
                0x91..=0x93 => {
                    let limit = if op == 0x93 { Val::null() } else { stack.pop().unwrap_or(Val::null()) };
                    let target = stack.pop().unwrap_or(Val::null());
                    let from = stack.pop().unwrap_or(Val::null());
                    let step = match op {
                        0x91 => self.step_to(f, from, target, limit),
                        0x92 => self.step_away(f, from, target, limit),
                        _ => self.step_towards(f, from, target),
                    };
                    stack.push(step);
                }
                0x94 => {
                    let from = stack.pop().unwrap_or(Val::null());
                    stack.push(self.step_random(f, from));
                }
                0x95 => {
                    let b = stack.pop().unwrap_or(Val::null());
                    let a = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(self.dist_between(f, a, b)));
                }
                0x96 => {
                    let b = stack.pop().unwrap_or(Val::null());
                    let a = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(self.dir_between(f, a, b)));
                }
                // get_steps_to(Ref, Trg, Min=0): route of direction numbers.
                0x175 => {
                    let min = stack.pop().unwrap_or(Val::null());
                    let target = stack.pop().unwrap_or(Val::null());
                    let from = stack.pop().unwrap_or(Val::null());
                    stack.push(self.steps_to(f, from, target, min));
                }
                0x50 => {
                    let value = match instruction.map(|i| i.operands) {
                        Some(Operands::Constant(value)) => value,
                        _ => Val::num(*words.get(pc).unwrap_or(&0) as i32 as f32),
                    };
                    pc += 1;
                    stack.push(value);
                }
                0x51 => {
                    stack.pop();
                }
                0x52 => {
                    let kind = *words.get(pc).unwrap_or(&5);
                    pc += 1;
                    let filter = *words.get(pc).unwrap_or(&0);
                    pc += 1;
                    let mut top = stack.pop().unwrap_or(Val::null());
                    // `for (var/datum/T)` and `for (var/client/C)` with no `in`: the
                    // compiler pushes `world` and then the loop var's type, and the
                    // loop visits every instance of that type, datums and clients
                    // included (dd.exe; tests/dd_worlds/typed_loops.dme). Atom types
                    // use the filter bits on `world` instead.
                    let typed = (kind == 5
                        && matches!(top.tag, 0x08..=0x0b | 0x20 | 0x24 | 0x3b | 0x3F)
                        && stack.last() == Some(&WORLD))
                        .then(|| {
                            stack.pop();
                            std::mem::replace(&mut top, WORLD)
                        });
                    // `for (k, v in X)` over anything but a list iterates X like
                    // `for (k in X)`; KeyValueIter then gives v null (dd.exe).
                    let kind = if kind == 20 && top.tag != 0x28 { 5 } else { kind };
                    let mut items: Vec<Val> = Vec::new();
                    let atom_contents = kind == 5 && top.tag == 0x29;
                    let plain_list = kind == 5 && top.tag == 0x28;
                    let plain_list_kv = kind == 20 && top.tag == 0x28;
                    // `for(x in world)`: every atom (dd.exe order: mobs, objs, areas, turfs).
                    let world_atoms = kind == 5 && top == WORLD;
                    // dd.exe applies the compiled atom filter to list iterators too;
                    // TG relies on it for `for (var/turf/T in contents)`, where
                    // `contents` reads as a plain /list rather than an atom source.
                    let filter_applies = typed.is_none()
                        && (plain_list || plain_list_kv || atom_contents || world_atoms || matches!(kind, 6..=8 | 13..=19))
                        && filter != 0
                        && filter & 0x1000 == 0;
                    match kind {
                        6 => {
                            let a = stack.pop().unwrap_or(Val::null());
                            items = self.block_items(f, a, top);
                        }
                        7 | 8 | 13 | 14 => {
                            let a = stack.pop().unwrap_or(Val::null());
                            items = self.dm_range_items(f, a, top, matches!(kind, 8 | 14), matches!(kind, 7 | 8))?;
                        }
                        // viewers, oviewers, hearers, ohearers (centre on top, as 0xe5..0xe8).
                        15..=18 => {
                            let a = stack.pop().unwrap_or(Val::null());
                            self.clear_range_members();
                            items = self.viewers_of(f, a, top, matches!(kind, 16 | 18), matches!(kind, 17 | 18))?;
                        }
                        19 => {
                            stack.push(top);
                            let (a, b) = pop_block_coords(stack);
                            items = self.block_coords(a, b);
                        }
                        _ if atom_contents => {
                            items = f.contained_atoms(top.data);
                        }
                        _ if typed.is_some() => {
                            let ty = typed.unwrap_or_else(Val::null);
                            if ty.tag == 0x3b {
                                items = self.vm_clients.borrow().iter().copied().map(Val::object).collect();
                            } else {
                                f.heap().for_each(&mut |id, _| {
                                    let value = Val::object(id);
                                    if self.istype_value(f, value, ty) {
                                        items.push(value);
                                    }
                                });
                            }
                        }
                        _ if world_atoms => {
                            items = f.list_items(WORLD_CONTENTS.data);
                        }
                        _ => {
                            let coll = top;
                            if coll.tag == 0x28 {
                                if kind == 20 {
                                    // `for (k, v in L)`: each item with its value (dd.exe).
                                    // A typed key filters the key/value pair as a unit.
                                    let lists = f.lists();
                                    for key in f.list_keys(coll.data) {
                                        if filter_applies && !atom_filter_accepts(f, filter, key) {
                                            continue;
                                        }
                                        items.push(key);
                                        items.push(lists.get(coll.data, key).unwrap_or_else(Val::null));
                                    }
                                } else {
                                    items = f.list_keys(coll.data);
                                }
                            }
                        }
                    }
                    if let Some(p) = &f.world.region_profile
                        && (atom_contents || world_atoms || typed.is_some() || matches!(kind, 6..=8 | 13..=19))
                    {
                        for &v in &items { p.object(f, v, false, "spatial-iteration"); }
                    }
                    if filter_applies && kind != 20 {
                        items.retain(|&item| atom_filter_accepts(f, filter, item));
                    }
                    f.iters.push(IterState { items, index: 0, kind });
                }


                0x53 => {
                    let mut pushed = Val::null();
                    let mut value20 = Val::null();
                    let mut more = false;
                    let mut kind20 = false;
                    if let Some(it) = f.iters.last_mut() {
                        kind20 = it.kind == 20;
                        if kind20 {
                            if it.index + 1 < it.items.len() {
                                pushed = it.items[it.index];
                                value20 = it.items[it.index + 1];
                                it.index += 2;
                                more = true;
                            }
                        } else if it.index < it.items.len() {
                            pushed = it.items[it.index];
                            it.index += 1;
                            more = true;
                        }
                    }
                    if !more
                        && let Some(it) = f.iters.pop()
                    {
                        for &value in &it.items {
                            counted::candidate(&f.world.ref_counts, value);
                        }
                    }
                    f.flag = more;
                    if kind20 {
                        stack.push(pushed);
                        // The exhausted iterator is gone, so the KeyValueIter after this
                        // assigns null without popping: push the value only while it runs.
                        if more {
                            stack.push(value20);
                        }
                    } else {
                        stack.push(pushed);
                    }
                }

                0x54 => {
                    if let Some(it) = f.iters.pop() {
                        f.saved_iters.push(it);
                    }
                }
                0x55 => {
                    if let Some(it) = f.iters.pop() {
                        for &value in &it.items {
                            counted::candidate(&f.world.ref_counts, value);
                        }
                    }
                    match f.saved_iters.pop() {
                        Some(it) => f.iters.push(it),
                        None => {
                            for it in f.iters.drain(..) {
                                for &value in &it.items {
                                    counted::candidate(&f.world.ref_counts, value);
                                }
                            }
                            return Err("bad loop operation".into());
                        }
                    }
                }
                0x5b => {
                    let tp = stack.pop().unwrap_or(Val::null());
                    let found = if tp.tag == 0x06 {
                        self.locate_text(f, stack, &self.string_of(tp.data), Val::null())
                    } else {
                        self.locate_type(f, stack, tp, WORLD)
                    };
                    if let Some(p) = &f.world.region_profile { p.object(f, found, false, "locate"); }
                    stack.push(found);
                }
                0x6c => {
                    // addtext(a, b, ...): concatenate every argument as text.
                    // n -> 1, so this is also what a variadic `+` chain compiles
                    // to; tg builds its HTML with it.
                    let argc = *words.get(pc).ok_or("missing addtext argument count")? as usize;
                    pc += 1;
                    let start = stack.len().checked_sub(argc).ok_or("missing addtext arguments")?;
                    let mut out = String::new();
                    for value in stack.drain(start..) {
                        self.append_text_value(&mut out, value);
                    }
                    self.push_generated_text(out, words, &mut pc, &mut budget, pair && _operands.is_none(), f, stack, &mut temporary_argument);
                }
                0x60 => {
                    if let Some(Instruction { next, operands: Operands::Constant(value), .. }) = instruction {
                        pc = next as usize;
                        stack.push(value);
                        continue;
                    }
                    let mut v = decode_value_val(words, &mut pc);
                    if v.tag == 0x29 { v.tag = PROTOTYPE_TAG; }
                    if v.tag == 0x08 {
                        v.data = *self.mob_classes.get(v.data as usize)
                            .ok_or_else(|| format!("invalid mob type {}", v.data))?;
                    }
                    if v.tag == 0x3E {
                        let resolved = self.class_paths.get(v.data as usize).cloned();
                        if self.tag3e_seen.get() < 8 {
                            self.tag3e_seen.set(self.tag3e_seen.get() + 1);
                            eprintln!("[tag3e] data={} path={:?}", v.data, resolved);
                        }
                        if let Some(p) = resolved {
                            v.tag = class_type_tag(&p);
                        }
                    }
                    stack.push(v);
                }
                0x61 => {
                    let second = stack.pop().unwrap_or_else(Val::null);
                    let icon = stack.pop().unwrap_or_else(Val::null);
                    stack.push(self.new_image(f, &[icon, second], Val::null())?);
                }
                0x62 | 0x63 | 0x64 | 0x65 => {
                    let var = self.assignment_target(f, decode_var(words, &mut pc))?;
                    let old = get_var(f, &var);
                    // A datum's operator++/operator--: `++A` calls it with no argument,
                    // `A++` with 1. A non-null result becomes the new A; the value of
                    // `++A` is that result (src when null), of `A++` the old A (dd.exe).
                    let symbol = if matches!(op, 0x62 | 0x63) { "++" } else { "--" };
                    let post = matches!(op, 0x63 | 0x65);
                    let one = [Val::num(1.0)];
                    let args: &[Val] = if post { &one } else { &[] };
                    if let Some(r) = self.call_operator_args(f, old, symbol, args, depth)? {
                        if r.tag != 0x00 {
                            self.assign(f, var, r, depth)?;
                        }
                        stack.push(if post || r.tag == 0x00 { old } else { r });
                        continue;
                    }
                    let delta = if op == 0x62 || op == 0x63 { 1.0 } else { -1.0 };
                    let new = Val::num(old.as_f32() + delta);
                    self.assign(f, var, new, depth)?;
                    if op == 0x62 || op == 0x64 {
                        stack.push(new);
                    } else {
                        stack.push(old);
                    }
                }
                0x66 | 0x67 => {
                    let var = self.assignment_target(f, decode_var(words, &mut pc))?;
                    // Statement `A++` / `++A` on a datum: operator++() runs and its result
                    // is discarded (dd.exe).
                    let symbol = if op == 0x66 { "++" } else { "--" };
                    if self.call_operator_args(f, get_var(f, &var), symbol, &[], depth)?.is_some() {
                        continue;
                    }
                    let cur = get_var(f, &var).as_f32();
                    let nv = if op == 0x66 { cur + 1.0 } else { cur - 1.0 };
                    self.assign(f, var, Val::num(nv), depth)?;
                }
                0x68 => {
                    let x = stack.pop().unwrap_or(Val::null()).as_f32();
                    stack.push(Val::num(x.abs()));
                }
                0xc2 | 0xc3 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(super::pure::trig_degrees(v, op == 0xc3)));
                }
                0xc4 | 0xc5 => {
                    // arcsin()/arccos() return degrees. A number outside -1..1 is NaN
                    // (dd.exe prints -nan(ind)); text is 0.
                    let v = stack.pop().unwrap_or(Val::null());
                    let x = v.as_f32();
                    let out = if v.tag == 0x06 {
                        0.0
                    } else if !(-1.0..=1.0).contains(&x) {
                        super::pure::DEFAULT_NAN
                    } else if op == 0xc4 {
                        x.asin().to_degrees()
                    } else {
                        x.acos().to_degrees()
                    };
                    stack.push(Val::num(out));
                }
                0x16a | 0x16b => {
                    // trunc() drops the fraction toward zero; fract() keeps the
                    // fractional part, and for negatives keeps the sign.
                    let v = stack.pop().unwrap_or(Val::null());
                    stack.push(self.map_components(v, if op == 0x16a { f32::trunc } else { f32::fract }));
                }
                0x187 => {
                    // lerp(a, b, factor).
                    let t = stack.pop().unwrap_or(Val::null()).as_f32();
                    let b = stack.pop().unwrap_or(Val::null()).as_f32();
                    let a = stack.pop().unwrap_or(Val::null()).as_f32();
                    stack.push(Val::num(a + (b - a) * t));
                }
                0x174 => {
                    // pow(x, -1), which is 1/x.
                    let v = stack.pop().unwrap_or(Val::null());
                    if let Some(r) = self.pow_operand(f, v, -1.0, depth)? {
                        stack.push(r);
                        continue;
                    }
                    let x = v.as_f32();
                    let r = 1.0 / x;
                    stack.push(Val::num(if r.is_nan() { super::pure::DEFAULT_NAN } else { r }));
                }
                0x178 => {
                    // refcount(x): references to x besides the one just pushed.
                    let target = stack.pop().unwrap_or(Val::null());
                    let n = self.refcount(f, stack, target);
                    stack.push(Val::num(n as f32));
                }
                0x69 => {
                    let x = stack.pop().unwrap_or(Val::null()).as_f32();
                    if x < 0.0 {
                        return Err(format!("illegal: sqrt({x:.6})"));
                    }
                    stack.push(Val::num(x.sqrt()));
                }
                0x6b => {
                    let angle = stack.pop().unwrap_or(Val::null()).as_f32();
                    let target = stack.pop().unwrap_or(Val::null());
                    // turn(Matrix, angle) is a turned copy (dd.exe).
                    if let Some(m) = self.matrix_components(f, target) {
                        let turned = self.matrix_op(f, m, 5, &[Val::num(angle)])?;
                        stack.push(self.new_matrix(f, turned).unwrap_or(Val::null()));
                        continue;
                    }
                    // turn(null, angle) is null.
                    if target.tag == 0 {
                        stack.push(Val::null());
                        continue;
                    }
                    // A positive angle turns counter-clockwise, in steps of 45 degrees
                    // truncated toward zero. An invalid direction (0, UP, NORTH|SOUTH)
                    // comes back unchanged for a zero step and is a random direction
                    // otherwise (DM reference; dd.exe, probe `worldfix`).
                    const ORDER: [i32; 8] = [1, 9, 8, 10, 2, 6, 4, 5];
                    let d = target.as_f32() as i32;
                    let steps = (angle / 45.0).trunc() as i64;
                    let out = if let Some(pos) = ORDER.iter().position(|x| *x == d) {
                        ORDER[(pos as i64 + steps).rem_euclid(8) as usize]
                    } else if steps == 0 {
                        d
                    } else {
                        ORDER[(self.next_u64() % 8) as usize]
                    };
                    stack.push(Val::num(out as f32));
                }
                // length(x), and length_char(x), which counts characters of text and
                // takes every other value through the same generic length.
                0x6d | 0x14d => {
                    let v = stack.pop().unwrap_or(Val::null());
                    if self.debug.len && self.tag3e_seen.get() < 200 && (pc - 1) != 505 && (pc - 1) != 564 {
                        if let Some(pp) = self.proc_paths.get(self.exec.cur_proc.get()) {
                            if pp.ends_with("/datum/controller/master/Initialize") {
                                self.tag3e_seen.set(self.tag3e_seen.get() + 1);
                                let n = if v.tag == 0x28 {
                                    self.positional_items(v).len() + f.lists().values_of(v.data).len()
                                } else { 0 };
                                eprintln!("[len] pc={} tag=0x{:x} listlen={} raw3e={}", pc - 1, v.tag, n, v.data);
                            }
                        }
                    }
                    let n = match v.tag {
                        0x28 if v == WORLD_CONTENTS => f.world_contents_len(),
                        0x28 => {
                            if let Some(count) = f.atom_contents_len(v.data) {
                                stack.push(Val::num(count as f32));
                                continue;
                            }
                            f.lists().len(v.data)
                        }
                        0x06 if op == 0x14d => self.string_of(v.data).chars().count(),
                        0x06 => self
                            .string_raw
                            .get(v.data as usize)
                            .map_or_else(|| self.string_of(v.data).len(), Vec::len),
                        0x0c | 0x27 => self.file_bytes(v).map_or(0, |bytes| {
                            if v.tag == 0x0c {
                                self.icon_store.resource_len(v.data).unwrap_or(bytes.len())
                            } else {
                                bytes.len()
                            }
                        }),
                        _ => 0,
                    };
                    stack.push(Val::num(n as f32));
                }
                0x6e => {
                    let end = stack.pop().unwrap_or(Val::null()).as_f32() as i64;
                    let start = stack.pop().unwrap_or(Val::null()).as_f32() as i64;
                    let tv = stack.pop().unwrap_or(Val::null());
                    let text = self.string_of(tv.data);
                    let bytes = text.as_bytes();
                    let len = bytes.len() as i64;
                    let boundary = |position: i64| {
                        if position < 0 { (len + position).max(0) }
                        else { position.saturating_sub(1).max(0).min(len) }
                    };
                    let s0 = boundary(start) as usize;
                    let e0 = if end == 0 { len } else { boundary(end) } as usize;
                    let e0 = e0.max(s0);
                    let out = String::from_utf8_lossy(&bytes[s0..e0]).into_owned();
                    self.push_generated_text(out, words, &mut pc, &mut budget, pair && _operands.is_none(), f, stack, &mut temporary_argument);
                }
                // splicetext(Text, Start, End, Insert) / splicetext_char(...).
                0x15f | 0x160 => {
                    let insert_v = stack.pop().unwrap_or(Val::null());
                    let end = stack.pop().unwrap_or(Val::null()).as_f32() as i64;
                    let start = stack.pop().unwrap_or(Val::null()).as_f32() as i64;
                    let text_v = stack.pop().unwrap_or(Val::null());
                    // dd.exe: a non-text Insert counts as "". A non-text Text gives the
                    // Insert alone, or null when the Insert is empty, whatever the
                    // bounds (probe `worldfix`, OpenDream `splicetext.dm`).
                    let insert = if insert_v.tag == 0x06 { self.string_of(insert_v.data) } else { String::new() };
                    if text_v.tag != 0x06 {
                        if insert.is_empty() {
                            stack.push(Val::null());
                        } else {
                            stack.push(Val { tag: 0x06, data: self.alloc_string(insert) });
                        }
                        continue;
                    }
                    let text = self.string_of(text_v.data);
                    let out = if op == 0x15f {
                        let bytes = text.as_bytes();
                        let (s, e) = splice_bounds(bytes.len(), start, end, false)?;
                        let mut out = bytes[..s].to_vec();
                        out.extend_from_slice(insert.as_bytes());
                        out.extend_from_slice(&bytes[e..]);
                        // A cut through a UTF-8 sequence leaves U+FFFD, as in dd.exe.
                        String::from_utf8_lossy(&out).into_owned()
                    } else {
                        let chars: Vec<char> = text.chars().collect();
                        let (s, e) = splice_bounds(chars.len(), start, end, !text.is_ascii())?;
                        let mut out: String = chars[..s].iter().collect();
                        out.push_str(&insert);
                        out.extend(&chars[e..]);
                        out
                    };
                    let id = self.alloc_string(out);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x74 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    if v.tag != 0x06 {
                        // dd.exe returns a non-text argument unchanged.
                        stack.push(v);
                        continue;
                    }
                    let text = self.string_of(v.data).to_uppercase();
                    let id = self.alloc_string(text);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x75 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    if v.tag != 0x06 {
                        // dd.exe returns a non-text argument unchanged.
                        stack.push(v);
                        continue;
                    }
                    let text = self.string_of(v.data).to_lowercase();
                    let id = self.alloc_string(text);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x76 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let out = match v.tag {
                        0x2a => v,
                        // strtod on the leading part: "12abc" is 12, "0x1A" 26, "inf" null.
                        0x06 => super::pure::text2num_radix(&self.string_of(v.data), 10)
                            .map_or_else(Val::null, Val::num),
                        _ => Val::null(),
                    };
                    stack.push(out);
                }
                0x77 => {
                    // num2text(N): `%g` with 6 significant digits, integers included
                    // (num2text(1234567) is "1.23457e+06").
                    let v = stack.pop().unwrap_or(Val::null());
                    let text = format_sigfigs(v.as_f32(), 6.0);
                    self.push_generated_text(text, words, &mut pc, &mut budget, pair && _operands.is_none(), f, stack, &mut temporary_argument);
                }
                0x78 => {
                    let mut k = pc;
                    let count = *words.get(k).unwrap_or(&0) as usize;
                    k += 1;
                    let mut pairs: Vec<(Val, usize)> = Vec::with_capacity(count.min(4096));
                    for _ in 0..count {
                        let v = remap_mob_type(decode_value_val(words, &mut k), self.mob_classes);
                        let label = *words.get(k).unwrap_or(&0) as usize;
                        k += 1;
                        pairs.push((v, label));
                    }
                    let default = *words.get(k).unwrap_or(&0) as usize;
                    let subject = stack.pop().unwrap_or(Val::null());
                    let mut target = default;
                    for (v, label) in &pairs {
                        if val_eq(&subject, v) {
                            target = *label;
                            break;
                        }
                    }
                    pc = target;
                }
                0x7b => {
                    let idx = stack.pop().unwrap_or(Val::null());
                    let lst = stack.pop().unwrap_or(Val::null());
                    // ListGet replaces the frame's scratch-B register with `idx`.
                    if super::refcount::counted::tracked(idx) {
                        f.set_aug_operand(idx);
                    } else if super::refcount::counted::tracked(f.aug_rhs) {
                        f.set_aug_operand(Val::null());
                    }
                    self.check_gc_read(f, lst);
                    let proxy = if lst.tag == 0x28 { f.world.vars_proxies.borrow().get(&lst.data).copied() } else { None };
                    if proxy == Some(VarProxy::Global) {
                        let value = self.global_var_read(f, idx)?;
                        self.check_gc_read(f, value);
                        stack.push(value);
                        continue;
                    }
                    if lst.tag == 0x29 && let Some(result) = self.call_operator(f, lst, "[]", idx, depth)? {
                        self.check_gc_read(f, result);
                        stack.push(result);
                        continue;
                    }
                    if idx.tag == 0x2a { list_index_in_bounds(f, lst, idx)?; }
                    // A list var read off a typepath (`P.ammo_type[1]`) or null is not a list;
                    // dd.exe reports "cannot read from list" for numeric indices and "bad index"
                    // for non-numeric indices (delrefs T23).
                    if matches!(lst.tag, 0x00 | 0x2A)
                        || is_typepath_list_default(lst)
                        || (lst.tag == 0x29 && !f.heap().exists(lst.data))
                    {
                        return Err(if idx.tag == 0x2a {
                            "cannot read from list"
                        } else {
                            "bad index"
                        }
                        .into());
                    }
                    let mut out = Val::null();
                    let mut vars_transform_owner = None;
                    if lst.tag == 0x06 {
                        out = self.text_index(lst, idx)?;
                    } else if lst == WORLD_CONTENTS {
                        out = f.world_contents_index(idx);
                    } else if lst.tag == 0x28 {
                        if let Some(value) = f.atom_contents_index(lst.data, idx) {
                            self.check_gc_read(f, value);
                            stack.push(value);
                            continue;
                        }
                        if idx.tag == 0x06 && idx.data == self.transform_id {
                            vars_transform_owner = proxy;
                        }
                        if let Some(proxy) = proxy {
                            if idx.tag == 0x06 {
                                out = self.vars_read_field(f, proxy, idx.data)?;
                            } else if idx.tag == 0x2a {
                                out = f.lists().index_get(lst.data, idx);
                            }
                        } else {
                            out = f.lists().index_get(lst.data, idx);
                            if let Some(p) = &f.world.region_profile { p.list_child(lst.data, out); }
                        }
                    } else if lst.tag == VEC_TAG {
                        if let Some(vec) = vector_of(self, lst) {
                            if idx.tag == 0x2a && idx.as_f32() >= 1.0 && idx.as_f32().fract() == 0.0 {
                                out = match idx.as_f32() as usize {
                                    1 => Val::num(vec.x),
                                    2 => Val::num(vec.y),
                                    3 if vec.dim >= 3 => Val::num(vec.z),
                                    _ => Val::null(),
                                };
                            }
                        }
                    } else if self.builtin_types.borrow().get(&lst.data)
                        .is_some_and(|t| t.path == "/savefile")
                    {
                        // A plain `F["key"]` read compiles to ListGet on dm.exe 516;
                        // only `F["key"] <<`/`>>` use Index and bind the slot.
                        let key = self.render_val(&idx);
                        out = self.savefile_read(f, lst.data, &key, depth)?;
                    }
                    // `A.vars["transform"]` compiles to ListGet, not a Var read.
                    // Apply the same copy-on-read rule as `A.transform`.
                    if let Some(VarProxy::Obj(owner)) = vars_transform_owner
                        && self.has_appearance_var(f, Val::object(owner))
                        && let Some(copy) = self.copy_matrix_value(f, out)
                    {
                        out = copy;
                    }
                    if lst.tag == 0x28 && self.is_filter(out) && self.filter_list_owner(f, lst).is_some() {
                        out = self.mark_inline_from_list(f, lst, out);
                    }
                    self.check_gc_read(f, out);
                    if here == 0x0b && let Some(dispatch) = signal_dispatch
                        && dispatch.singleton(self, f, words, out, stack)
                    {
                        // Preserve the previous assignment operand for PushEval.
                        last_aug_operand = Some(0x1f);
                        pc = 0x28;
                        continue;
                    }
                    stack.push(out);
                }
                0x7c => {
                    let idx = stack.pop().unwrap_or(Val::null());
                    if idx.tag == 0x20 {
                        self.typekey_sets.set(self.typekey_sets.get() + 1);
                    }
                    let lst = stack.pop().unwrap_or(Val::null());
                    let value = stack.pop().unwrap_or(Val::null());
                    // ListSet replaces the frame's scratch-B register with `idx`.
                    if super::refcount::counted::tracked(idx) {
                        f.set_aug_operand(idx);
                    } else if super::refcount::counted::tracked(f.aug_rhs) {
                        f.set_aug_operand(Val::null());
                    }
                    if let Err(err) = self.exec_list_set(f, stack, lst, idx, value, depth) {
                        if !f.error_reported && self.exec.open_tries.get() == 0 && f.proc_index < self.procs.len() {
                            self.capture_error_origin(f, &err);
                            f.error_reported = true;
                            let _active = super::refcount::ActiveFrame::enter(&self.exec, f);
                            let _val_root = super::refcount::CountedRoots::enter_one(
                                &self.exec, &self.world.ref_counts, value,
                            );
                            self.report_frame_error(self.exec.cur_proc.get(), f, &err);
                        }
                        return Err(err);
                    }
                }
                // rgb(r, g, b, a) the compiler couldn't fold.
                0x113 => {
                    let alpha = stack.pop().unwrap_or_else(Val::null);
                    let b = f64::from(stack.pop().unwrap_or_else(Val::null).as_f32());
                    let g = f64::from(stack.pop().unwrap_or_else(Val::null).as_f32());
                    let r = f64::from(stack.pop().unwrap_or_else(Val::null).as_f32());
                    // Here the alpha is always written: null is 0 (dd.exe).
                    let alpha = Some(super::colors::channel_trunc(f64::from(alpha.as_f32())));
                    let id = self.alloc_string(super::colors::hex([r, g, b].map(super::colors::channel_trunc), alpha));
                    stack.push(Val { tag: 0x06, data: id });
                }
                // rgb(x, y, z, a, space): stack x, y, z, alpha (null when absent), space.
                0x161 => {
                    let space = stack.pop().unwrap_or_else(Val::null).as_f32() as i32;
                    let alpha = stack.pop().unwrap_or_else(Val::null);
                    let z = f64::from(stack.pop().unwrap_or_else(Val::null).as_f32());
                    let y = f64::from(stack.pop().unwrap_or_else(Val::null).as_f32());
                    let x = f64::from(stack.pop().unwrap_or_else(Val::null).as_f32());
                    // RGB components truncate; ones computed from another space round.
                    let rgb = if matches!(space, 1..=3) {
                        super::colors::from_space(space, [x, y, z]).map(super::colors::channel_round)
                    } else {
                        [x, y, z].map(super::colors::channel_trunc)
                    };
                    // Only a number is an alpha; null (no alpha given) and text leave it out.
                    let alpha = (alpha.tag == 0x2A).then(|| super::colors::channel_trunc(f64::from(alpha.as_f32())));
                    let id = self.alloc_string(super::colors::hex(rgb, alpha));
                    stack.push(Val { tag: 0x06, data: id });
                }
                // gradient(item, ..., index) takes one argument list; gradient(G, index)
                // is GradientIndex.
                0x163 | 0x164 => {
                    let out = if op == 0x164 {
                        let args = stack.pop().unwrap_or_else(Val::null);
                        self.gradient_args(f, args)?
                    } else {
                        let index = stack.pop().unwrap_or_else(Val::null);
                        let list = stack.pop().unwrap_or_else(Val::null);
                        self.gradient_list(f, list, index)?
                    };
                    let id = self.alloc_string(out);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x162 => {
                    let space = stack.pop().unwrap_or_else(Val::null).as_f32() as i32;
                    let color = stack.pop().unwrap_or_else(Val::null);
                    let text = match color.tag {
                        0 => None,
                        0x06 => Some(self.string_of(color.data)),
                        _ => return Err("bad color".into()),
                    };
                    let values = super::colors::channels(text.as_deref(), space)?;
                    stack.push(Val { tag: 0x28, data: f.push_list(values) });
                }
                0x188 => {
                    // values_sum(L): the sum of L's associated values that are numbers
                    // (DM reference; 0 for a list with no associations).
                    let list = stack.pop().unwrap_or_else(Val::null);
                    stack.push(Val::num(super::pure::values_fold(&f.lists(), list, false)));
                }
                0x16d => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    f.flag = value.tag == 0x2a && value.as_f32().is_infinite();
                }
                0x185 => {
                    let expected = stack.pop().unwrap_or_else(Val::null);
                    let value = stack.pop().unwrap_or_else(Val::null);
                    // astype(): the same type test as istype().
                    let valid = self.istype_value(f, value, expected);
                    stack.push(if valid { value } else { Val::null() });
                }
                // text2ascii(T, pos) / text2ascii_char(T, pos). The _char form counts
                // characters only when the text has multibyte ones (dd.exe: on ASCII text it
                // is the byte form, so a position past the end is 0); then pos 0 and
                // positions past len+1 read the first character, len+1 and before-the-start
                // give 0.
                0xdb | 0x14c => {
                    let index = stack.pop().unwrap_or_else(Val::null).as_f32() as i64;
                    let value = stack.pop().unwrap_or_else(Val::null);
                    let mut code = 0;
                    let text = if value.tag == 0x06 { self.string_of(value.data) } else { String::new() };
                    if op == 0x14c && !text.is_ascii() {
                        let chars: Vec<char> = text.chars().collect();
                        let n = chars.len() as i64;
                        let at = if index == 0 || index > n + 1 { 0 } else if index < 0 { n + index } else { index - 1 };
                        if let Ok(at) = usize::try_from(at) {
                            code = chars.get(at).map_or(0, |&c| c as u32);
                        }
                    } else if value.tag == 0x06 {
                        let offset = if index < 0 { text.len() as i64 + index }
                            else { index.saturating_sub(1).max(0) };
                        if let Ok(offset) = usize::try_from(offset)
                            && offset < text.len()
                        {
                            code = text.get(offset..).and_then(|tail| tail.chars().next())
                                .unwrap_or(char::REPLACEMENT_CHARACTER) as u32;
                        }
                    }
                    stack.push(Val::num(code as f32));
                }
                0xdc => {
                    // ascii2text(code): the character with that code point; "" if invalid.
                    let code = stack.pop().unwrap_or_else(Val::null).as_f32();
                    let text = char::from_u32(code as u32).filter(|_| code >= 1.0).map(String::from).unwrap_or_default();
                    let id = self.alloc_string(text);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x7d => {
                    let ty = stack.pop().unwrap_or(Val::null());
                    let v = stack.pop().unwrap_or(Val::null());
                    let ok = self.istype_value(f, v, ty);
                    if self.debug.stage && self.gv_newop_seen.get() < 200 && pc - 1 > 1200 {
                        if let Some(pp) = self.proc_paths.get(self.exec.cur_proc.get()) {
                            if pp.ends_with("/datum/controller/master/Initialize") {
                                self.gv_newop_seen.set(self.gv_newop_seen.get() + 1);
                                eprintln!(
                                    "[istype] here={} ty=0x{:x}/{} v=0x{:x}/{} tc_path={} ok={}",
                                    pc - 1, ty.tag, ty.data, v.tag, v.data,
                                    self.class_paths.get(ty.data as usize).cloned().unwrap_or_default(),
                                    ok
                                );
                            }
                        }
                    }
                    stack.push(Val::num(if ok { 1.0 } else { 0.0 }));
                }
                0x7e | 0x7f | 0x80 => {
                    let bv = stack.pop().unwrap_or(Val::null());
                    let av = stack.pop().unwrap_or(Val::null());
                    let symbol = match op { 0x7e => "&", 0x7f => "|", _ => "^" };
                    if av.tag == 0x28 {
                        stack.push(self.list_bitwise(f, symbol, av, bv));
                        continue;
                    }
                    if let Some(result) = self.call_operator(f, av, symbol, bv, depth)? {
                        stack.push(result);
                        continue;
                    }
                    if let Some(rule) = self.arith_rule(symbol, av, bv) {
                        if let Some(error) = self.arith_error(f, symbol, av, bv, &rule) {
                            return Err(error);
                        }
                        if let super::arith::Arith::Value(v) = rule {
                            stack.push(v);
                            continue;
                        }
                    }
                    let symbol = match op { 0x7e => "&", 0x7f => "|", _ => "^" };
                    stack.push(Val::num(super::pure::bit_op(symbol, av.as_f32(), bv.as_f32(), false)));
                }
                0x81 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    if let Some(result) = self.call_operator_args(f, v, "~", &[], depth)? {
                        stack.push(result);
                        continue;
                    }
                    if v.tag == 0x29 && let Some(result) = self.matrix_arith(f, "~", v, Val::null()) {
                        stack.push(result?);
                        continue;
                    }
                    stack.push(Val::num(super::pure::bit_op("~", v.as_f32(), 0.0, false)));
                }
                0x82 => {
                    let bv = stack.pop().unwrap_or(Val::null());
                    let av = stack.pop().unwrap_or(Val::null());
                    if let Some(r) = self.call_operator(f, av, "<<", bv, depth)? {
                        stack.push(r);
                        continue;
                    }
                    if let Some(rule) = self.arith_rule("<<", av, bv) {
                        if let Some(error) = self.arith_error(f, "<<", av, bv, &rule) {
                            return Err(error);
                        }
                        if let super::arith::Arith::Value(v) = rule {
                            stack.push(v);
                            continue;
                        }
                    }
                    stack.push(Val::num(super::pure::bit_op("<<", av.as_f32(), bv.as_f32(), false)));
                }
                0x83 => {
                    let bv = stack.pop().unwrap_or(Val::null());
                    let av = stack.pop().unwrap_or(Val::null());
                    if let Some(r) = self.call_operator(f, av, ">>", bv, depth)? {
                        stack.push(r);
                        continue;
                    }
                    if let Some(rule) = self.arith_rule(">>", av, bv) {
                        if let Some(error) = self.arith_error(f, ">>", av, bv, &rule) {
                            return Err(error);
                        }
                        if let super::arith::Arith::Value(v) = rule {
                            stack.push(v);
                            continue;
                        }
                    }
                    stack.push(Val::num(super::pure::bit_op(">>", av.as_f32(), bv.as_f32(), false)));
                }
                0x84 => {
                    // DbgFile(strId): source file for error reports.
                    let id = *words.get(pc).unwrap_or(&super::errors::NO_FILE);
                    pc += 1;
                    self.note_dbg_file(f, id);
                }
                0x85 => {
                    // DbgLine(line): source line for error reports.
                    let line = *words.get(pc).unwrap_or(&0);
                    pc += 1;
                    self.note_dbg_line(f, line);
                }
                0x9a => {
                    let name = stack.pop().unwrap_or(Val::null());
                    // A file that can't be read gives null (dd.exe, probe `worldfix`).
                    match self.file_bytes(name) {
                        Some(bytes) => {
                            let id = self.alloc_string(super::builtins::text_from_disk(&bytes));
                            stack.push(Val { tag: 0x06, data: id });
                        }
                        None => stack.push(Val::null()),
                    }
                }
                0xe4 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(f32::from(matches!(v.tag, 0x0c | 0x27))));
                }
                // ftime(File, IsCreationTime): the file's modified (or created) time as
                // a realtime value. A file that can't be read reads as the Unix epoch,
                // as in dd.exe (probe `worldfix`).
                0x16f => {
                    let creation = stack.pop().unwrap_or(Val::null());
                    let file = stack.pop().unwrap_or(Val::null());
                    let creation = self.truthy(&creation);
                    let path = self.resolve_path(&self.render_val(&file));
                    let unix = std::fs::metadata(&path)
                        .and_then(|meta| if creation { meta.created() } else { meta.modified() })
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0.0, |d| d.as_secs() as f64);
                    stack.push(Val::num(((unix - BYOND_EPOCH_UNIX_SECS) * 10.0) as f32));
                }
                // ispointer(Value): tag 0x3C (OPCODES 0x166).
                0x166 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(f32::from(v.tag == 0x3C)));
                }
                0x9e => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let deleted = v.tag == 0x29 && f.heap().allocated_class(v.data) == Some(DELETED_CLASS);
                    stack.push(Val::num(f32::from(v.tag == 0 || deleted)));
                }
                0x9f => {
                    let v = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(if v.tag == 0x2A { 1.0 } else { 0.0 }));
                }
                0xa0 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    stack.push(Val::num(if v.tag == 0x06 { 1.0 } else { 0.0 }));
                }
                0x05 => {
                    // stat(name, value): a line on usr's current stat panel.
                    let value = stack.pop().unwrap_or(Val::null());
                    let name = stack.pop().unwrap_or(Val::null());
                    self.op_stat(f, name, value)?;
                }
                0xa1 => {
                    // statpanel(panel, name, value): one line on that panel.
                    let value = stack.pop().unwrap_or(Val::null());
                    let name = stack.pop().unwrap_or(Val::null());
                    let panel = stack.pop().unwrap_or(Val::null());
                    self.op_statpanel(f, panel, name, value)?;
                }
                // statpanel(panel): sets the test flag when panel is the client's current
                // one and pushes nothing.
                0xa2 => {
                    // statpanel(panel): switch the default panel; the test
                    // flag says whether usr is looking at it. Pushes nothing.
                    let panel = stack.pop().unwrap_or(Val::null());
                    f.flag = self.op_statpanel_check(f, panel)?;
                }
                // Legacy markers around a waitfor block: a counter dd.exe no longer reads.
                0xa3 | 0xa4 => {}
                0xa5 | 0xa6 => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let mut vals: Vec<Val> = (0..argc).map(|_| stack.pop().unwrap_or(Val::null())).collect();
                    // The engine folds from the stack top, i.e. the last written
                    // argument, so keep pop order rather than reversing to source order.
                    // min(L)/max(L) take the list's keys; an empty list gives null.
                    if let [list] = vals[..] && list.tag == 0x28 {
                        vals = f.list_keys(list.data);
                    }
                    stack.push(self.extremum(f, op == 0xa5, vals)?);
                }
                0xa7 => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let argsv = pop_arguments(stack, argc);
                    let mut items: Vec<Val> = Vec::new();
                    for a in &argsv {
                        if a.tag == 0x06 {
                            let group = self.string_of(a.data);
                            if group.ends_with("/proc") || group.ends_with("/verb") {
                                items.extend(self.proc_paths.iter().enumerate().filter_map(|(index, path)| {
                                    let (owner, _) = path.rsplit_once('/')?;
                                    (owner == group).then_some(Val { tag: 0x26, data: index as u32 })
                                }));
                            }
                            continue;
                        }
                        // A type and everything that inherits from it (so typesof(/datum)
                        // has /obj and /mob), each with its own path tag. Anything that
                        // isn't a type path (null, numbers) adds nothing (dd.exe).
                        if !matches!(a.tag, 0x08..=0x0B | 0x20 | IMAGE_PATH) || a.data as usize >= self.class_paths.len() {
                            continue;
                        }
                        // The class hierarchy is fixed for the loaded DMB. Cache
                        // the descendant ids for this root, in type_order order,
                        // and build a fresh DM list each call so callers can
                        // mutate their result. The old scan walked every class
                        // on every typesof()/typecacheof() call.
                        let root = a.data;
                        let ids = if let Some(ids) = self.type_descendants.borrow().get(&root).cloned() {
                            ids
                        } else {
                            let mut memo = vec![0u8; self.class_paths.len()];
                            memo[root as usize] = 1;
                            let classes = memo.len();
                            let parent_of = |class: usize| match self.world.class_parents.get(class) {
                                Some(&parent) if parent != 0xFFFF && (parent as usize) < classes => Some(parent as usize),
                                _ => None,
                            };
                            let mut ids = Vec::new();
                            for &i in self.type_order {
                                if i >= memo.len() {
                                    continue;
                                }
                                let mut class = i;
                                let mut steps = 0;
                                let verdict = loop {
                                    if memo[class] != 0 {
                                        break memo[class];
                                    }
                                    steps += 1;
                                    match parent_of(class) {
                                        Some(parent) if steps < 256 => class = parent,
                                        _ => break 2,
                                    }
                                };
                                let mut class = i;
                                while memo[class] == 0 {
                                    memo[class] = verdict;
                                    match parent_of(class) {
                                        Some(parent) => class = parent,
                                        None => break,
                                    }
                                }
                                if verdict == 1 {
                                    ids.push(i);
                                }
                            }
                            let ids = Rc::new(ids);
                            self.type_descendants.borrow_mut().insert(root, Rc::clone(&ids));
                            ids
                        };
                        for &i in ids.iter() {
                            items.push(Val { tag: self.world.class_path_tag(i), data: i as u32 });
                        }
                    }
                    let id = f.push_list(items);
                    stack.push(Val { tag: 0x28, data: id });
                }
                0xa9 => {
                    let kind = *words.get(pc).unwrap_or(&5);
                    pc += 1;
                    if self.debug.isin {
                        eprintln!(
                            "[isin] kind={} stack={:?}",
                            kind,
                            stack.iter().rev().take(4).map(|v| (v.tag, v.data, v.as_f32())).collect::<Vec<_>>()
                        );
                    }
                    let mut found = false;
                    match kind {
                        11 => {
                            // x in lo to hi : stack lo, hi, x
                            let x = stack.pop().unwrap_or(Val::null());
                            let hi = stack.pop().unwrap_or(Val::null());
                            let lo = stack.pop().unwrap_or(Val::null());
                            let xv = if x.tag == 0x2a { x.as_f32() } else { 0.0 };
                            found = xv >= lo.as_f32() && xv <= hi.as_f32();
                        }
                        6 => {
                            // block(corner_a, corner_b) membership: stack a, b, x (spatial stub)
                            stack.pop();
                            stack.pop();
                            stack.pop();
                            found = false;
                        }
                        19 => {
                            // block(x1,y1,z1,x2,y2,z2) membership: padded coords then x
                            for _ in 0..7 {
                                stack.pop();
                            }
                            found = false;
                        }
                        _ => {
                            // 5 = Value: stack container, x
                            let needle = stack.pop().unwrap_or(Val::null());
                            let cont = stack.pop().unwrap_or(Val::null());
                            if cont.tag == 0x28 {
                                // An overlays or underlays list tests a mutable appearance by its
                                // current snapshot. Find() and ordinary lists use the original value.
                                let needle = if needle.tag == 0x29
                                    && f.heap().class_of(needle.data).is_some_and(|class| self.world.dir_set.is_mutable_class(class))
                                    && self.overlay_list_owner(cont.data).is_some()
                                {
                                    self.read_appearance(f, needle)
                                } else {
                                    needle
                                };
                                found = f.with_list_positions(cont.data, |items| {
                                    if self.debug.isin {
                                        eprintln!(
                                            "[isin2] cont={} len={} items={:?} needle=({},{},{})",
                                            cont.data,
                                            items.len(),
                                            items.iter().take(4).map(|v| (v.tag, v.data, v.as_f32())).collect::<Vec<_>>(),
                                            needle.tag, needle.data, needle.as_f32()
                                        );
                                    }
                                    items.iter().any(|it| val_eq(it, &needle))
                                });
                                if !found && f.lists().is_alist(cont.data) {
                                    found = f.lists().contains(cont.data, needle);
                                }
                            } else if cont == WORLD {
                                // Every atom is in the world, wherever it is; datums are not.
                                found = needle.tag == 0x29 && matches!(object_tag(f, needle.data), 0x08..=0x0B);
                            } else if cont.tag == 0x29 && matches!(object_tag(f, cont.data), 0x08..=0x0B) {
                                // An atom container: its contents.
                                found = needle.tag == 0x29 && f.contained_atoms(cont.data).contains(&needle);
                            }
                        }
                    }
                    f.flag = found;
                }

                0xb5 => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let argv = pop_frame_args(stack, argc);
                    let name = stack.pop().unwrap_or(Val::null());
                    let recv = stack.pop().unwrap_or(Val::null());
                    if name.tag != 0x26 && (name.tag != 0x06 || !self.truthy(&name)) {
                        return Err(self.missing_call_selector(f, recv));
                    }
                    let mut out = Val::null();
                    let mut found = None;
                    if name.tag == 0x06 && !self.string_text(name.data).starts_with('/') {
                        // call(object, "name")(): a virtual call by name on the receiver.
                        out = self.invoke(Var::DynamicProc(name.data), argv, f, depth, None, Some(recv))?;
                        if self.exec.suspended.get() {
                            self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                            return Ok(Outcome::Yielded);
                        }
                        stack.push(out);
                        continue;
                    }
                    if name.tag == 0x06 {
                        let path = self.string_of(name.data);
                        if path.starts_with('/') {
                            found = self.proc_index.get(&path).copied();
                            if found.is_none() {
                                for (i, p) in self.proc_paths.iter().enumerate() {
                                    if p.ends_with(&path) {
                                        found = Some(i);
                                        break;
                                    }
                                }
                            }
                        }
                    } else if name.tag == 0x26 {
                        found = Some(name.data as usize);
                    }
                    if let Some(i) = found {
                        out = self.call_frame_args(i, argv, depth + 1, recv, f)?;
                        if self.exec.suspended.get() {
                            self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                            return Ok(Outcome::Yielded);
                        }
                    } else {
                        self.diagnose(f, format!("call() target {} not resolved", self.describe_arg(f, name)));
                    }
                    stack.push(out);
                }
                0xc7 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let text = if v.tag == 0x06 {
                        self.string_of(v.data)
                    } else {
                        format_val(&v, self.strings)
                    };
                    if self.crash_seen.get() < 3 {
                        self.crash_seen.set(self.crash_seen.get() + 1);
                        eprintln!("[crash] {}", text);
                        let cs = self.exec.call_stack.borrow();
                        for (d, i) in cs.iter().rev().take(14).enumerate() {
                            let name = self
                                .proc_paths
                                .get(*i)
                                .cloned()
                                .unwrap_or_else(|| format!("proc[{i}]"));
                            eprintln!("[crash] frame {d}: {name}");
                        }
                    }
                    return Err(format!("CRASH: {text}"));
                }
                0xb7 => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    stack.push(self.list_to_params(f, value)?);
                }
                0xbc => {
                    let name = stack.pop().unwrap_or_else(Val::null);
                    let target = stack.pop().unwrap_or_else(Val::null);
                    let found = name.tag == 0x06 && self.has_call(target, &self.string_of(name.data));
                    stack.push(Val::num(f32::from(found)));
                }
                0xc8 => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let mut vals: Vec<Val> = Vec::with_capacity(argc * 2);
                    for _ in 0..(argc * 2) {
                        vals.push(stack.pop().unwrap_or(Val::null()));
                    }
                    vals.reverse();
                    // NewAssocList: `list("x", "a"=1)`. The compiler gives positional entries
                    // a number key, so those become plain items; the rest are set in order,
                    // so a repeated key keeps one item and the last value (dd.exe).
                    let id = f.push_list(Vec::new());
                    let lists = f.lists();
                    for pair in vals.chunks(2) {
                        if let [key, value] = *pair {
                            if key.tag == 0x2a {
                                lists.append(id, &[value], &[]);
                            } else {
                                lists.set(id, key, value);
                            }
                        }
                    }
                    stack.push(Val { tag: 0x28, data: id });
                }
                0xcb => {
                    let lst = stack.pop().unwrap_or(Val::null());
                    let pv = stack.pop().unwrap_or(Val::null());
                    let mut found = None;
                    if pv.tag == 0x26 {
                        found = Some(pv.data as usize);
                    } else if pv.tag == 0x06 {
                        let path = self.text_to_path(&self.string_of(pv.data));
                        found = (path.tag == 0x26).then_some(path.data as usize);
                    }
                    // `call(/proc/p)(arglist(L))`: L's keyed items are named arguments.
                    let r = match found {
                        Some(i) => self.call_frame_args(i, self.bind_frame_args(i, lst, f)?, depth + 1, Val::null(), f)?,
                        None => return Err("bad proc".into()),
                    };
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    stack.push(r);
                }
                0xcc => {
                    let list = stack.pop().unwrap_or_else(Val::null);
                    let proc = stack.pop().unwrap_or_else(Val::null);
                    let receiver = stack.pop().unwrap_or_else(Val::null);
                    let result = match proc.tag {
                        0x26 => {
                            let pid = proc.data as usize;
                            self.call_frame_args(pid, self.bind_frame_args(pid, list, f)?, depth + 1, receiver, f)?
                        }
                        0x06 if self.truthy(&proc) => {
                            self.invoke(Var::DynamicProc(proc.data), CallArgs::from_slice(&[]), f, depth, Some(list), Some(receiver))?
                        }
                        _ => return Err(self.missing_call_selector(f, receiver)),
                    };
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    stack.push(result);
                }
                0xd0 | 0xd1 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let vals = if v.tag == 0x28 { f.list_keys(v.data) } else { vec![v] };
                    stack.push(self.extremum(f, op == 0xd0, vals)?);
                }
                0xd2 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let r = self.next_rand();
                    if v.tag == 0x28 {
                        let items = f.list_keys(v.data);
                        if items.is_empty() {
                            return Err("pick() from empty list".into());
                        } else {
                            let idx = ((r as f64) * items.len() as f64) as usize;
                            stack.push(items[idx.min(items.len() - 1)]);
                        }
                    } else {
                        // pick(x) with one non-list argument is x (checked with dd.exe).
                        stack.push(v);
                    }
                }
                0xd3 => {
                    let list = stack.pop().ok_or("missing image arglist")?;
                    stack.push(self.new_image(f, &[], list)?);
                }
                0xd4 => {
                    let argc = *words.get(pc).ok_or("missing image argument count")? as usize;
                    pc += 1;
                    let start = stack.len().checked_sub(argc).ok_or("missing image arguments")?;
                    let args = stack.split_off(start);
                    stack.push(self.new_image(f, &args, Val::null())?);
                }
                0xd7 => {
                    let value = stack.pop().unwrap_or_else(Val::null);
                    let resource = if matches!(value.tag, 0x06 | 0x27) {
                        self.file_bytes(value).map(|bytes| {
                            self.icon_store.cache_file_resource(self.render_val(&value), bytes.into_owned())
                        }).unwrap_or_else(Val::null)
                    } else if matches!(value.tag, PIXELS | 0x29) {
                        // fcopy_rsc(icon) makes a cache entry that stringifies to
                        // "" and whose fcopy()/savefile bytes are the icon's DMI.
                        // length()/md5() instead report dd.exe's short DDMI
                        // operation string, recorded in resource_meta.
                        match (self.icon_file_bytes(value), self.icon_ref_bytes(value)) {
                            (Some(bytes), Some(reference)) => {
                                let logical_len = reference.len();
                                let resource = self.icon_store.cache_resource(String::new(), bytes);
                                self.icon_store.set_resource_meta(resource.data, logical_len, reference);
                                resource
                            }
                            _ => Val::null(),
                        }
                    } else {
                        value
                    };
                    stack.push(resource);
                }
                0xf5 => {
                    let thing = stack.pop().unwrap_or(Val::null());
                    // /list shares tag 0x28 with list values, but only its
                    // reserved type value is a path.
                    let ok = thing == LIST_TYPE || matches!(thing.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | 0x24 | 0x3b | 0x3F | 0x59)
                        && (thing.tag != 0x3b || thing.data == 0);
                    stack.push(Val::num(if ok { 1.0 } else { 0.0 }));
                }
                0xf7 => {
                    let name = stack.pop().unwrap_or(Val::null());
                    let rel = self.string_of(name.data);
                    let p = self.resolve_path(&rel);
                    let mut exists = p.exists();
                    if !exists
                        && (rel.ends_with("libauxlua.so")
                            || rel.ends_with("libdreamluau.so")
                            || rel.ends_with("auxlua.dll")
                            || rel.ends_with("dreamluau.dll"))
                    {
                        exists = true;
                    }
                    stack.push(Val::num(if exists { 1.0 } else { 0.0 }));
                }
                // Check2Numbers / Check3Numbers (`for (i in a to b [step c])`): the
                // bounds must already be numbers; null and text raise `bad number`.
                0xfc | 0xfe => {
                    let n = if op == 0xfc { 2 } else { 3 };
                    if stack.len() < n || stack[stack.len() - n..].iter().any(|v| v.tag != 0x2A) {
                        return Err("bad number".into());
                    }
                }
                0xfd => {
                    let start_word = pc - 1;
                    let label = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let var = decode_var(words, &mut pc);
                    let n = stack.len();
                    if self.debug.mi && self.copy_seen.get() < 30 {
                        if let Some(pp) = self.proc_paths.get(self.exec.cur_proc.get()) {
                            if pp.ends_with("/datum/controller/master/Initialize") {
                                self.copy_seen.set(self.copy_seen.get() + 1);
                                eprintln!("[mifr] pc={} label={} stack={} now={}", start_word, label, n, self.now.get());
                            }
                        }
                    }
                    if n < 2 {
                        return Err(format!(
                            "ForRange stack underflow: stack={} pc={} proc={} now={}",
                            n,
                            pc,
                            self.proc_paths.get(self.exec.cur_proc.get()).cloned().unwrap_or_default(),
                            self.now.get()
                        ));
                    }
                    let end = stack[n - 1].as_f32();
                    let cur = stack[n - 2].as_f32();
                    if cur <= end {
                        self.assign(f, var, Val::num(cur), depth)?;
                        stack[n - 2] = Val::num(cur + 1.0);
                    } else {
                        pc = label;
                    }
                }
                0xff => {
                    let label = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let var = decode_var(words, &mut pc);
                    let n = stack.len();
                    if n < 3 {
                        return Err(format!("ForRangeStep stack underflow: stack={} pc={} proc={} now={}", n, pc, self.proc_paths.get(self.exec.cur_proc.get()).cloned().unwrap_or_default(), self.now.get()));
                    }
                    let step = stack[n - 1].as_f32();
                    let end_v = stack[n - 2].as_f32();
                    let cur = stack[n - 3].as_f32();
                    let done = step.is_nan()
                        || step == 0.0
                        || (step > 0.0 && cur > end_v)
                        || (step < 0.0 && cur < end_v);
                    if done {
                        pc = label;
                    } else {
                        self.assign(f, var, Val::num(cur), depth)?;
                        stack[n - 3] = Val::num(cur + step);
                    }
                }
                // splittext(Text, Delimiter, Start, End, include_delimiters) and the _char
                // form (dd.exe, tests/probes_diff/textpos). Start and End only bound where
                // delimiters are looked for: the text outside stays on the first and last
                // pieces. A text delimiter may start at End; a /regex one is searched in
                // the text before End, and its groups (null when unmatched) follow each
                // piece, after the whole match when delimiters are included.
                0x136 | 0x157 => {
                    let include = stack.pop().unwrap_or(Val::null());
                    let include = self.truthy(&include);
                    let end_v = stack.pop().unwrap_or(Val::null());
                    let start_v = stack.pop().unwrap_or(Val::null());
                    let dlv = stack.pop().unwrap_or(Val::null());
                    let tv = stack.pop().unwrap_or(Val::null());
                    let t = if tv.tag == 0x06 { self.string_of(tv.data) } else { String::new() };
                    let chars = op == 0x157;
                    let len = if chars { t.chars().count() } else { t.len() } as i64;
                    let resolve = |v: Val, default: i64| {
                        let p = if v.tag == 0x2A { v.as_f32() as i64 } else { 0 };
                        (if p == 0 { default } else if p < 0 { len + 1 + p } else { p }).clamp(1, len + 1)
                    };
                    // A 1-based position as a byte offset.
                    let to_byte = |u: i64| -> usize {
                        if chars {
                            t.char_indices().nth((u - 1) as usize).map_or(t.len(), |(i, _)| i)
                        } else {
                            let mut b = ((u - 1) as usize).min(t.len());
                            while !t.is_char_boundary(b) {
                                b += 1;
                            }
                            b
                        }
                    };
                    let (from, limit) = (to_byte(resolve(start_v, 1)), to_byte(resolve(end_v, len + 1)));
                    let text = |piece: &str| Val { tag: 0x06, data: self.alloc_string(piece.to_owned()) };
                    let mut items: Vec<Val> = Vec::new();
                    if t.is_empty() {
                        // dd.exe: splitting null or "" gives an empty list.
                    } else if self.regex_store.contains(dlv) {
                        let mut last = 0;
                        for spans in self.regex_split(dlv, &t, from, limit)? {
                            let (m_start, m_end) = spans[0].unwrap_or((last, last));
                            items.push(text(&t[last..m_start]));
                            for (i, span) in spans.iter().enumerate() {
                                if i == 0 && !include {
                                    continue;
                                }
                                items.push(span.map_or_else(Val::null, |(a, b)| text(&t[a..b])));
                            }
                            last = m_end;
                        }
                        items.push(text(&t[last..]));
                    } else {
                        let dl = if dlv.tag == 0x06 { self.string_of(dlv.data) } else { String::new() };
                        if dl.is_empty() {
                            // An empty delimiter splits into characters.
                            items.extend(t.chars().map(|c| text(&c.to_string())));
                        } else {
                            let (mut last, mut at) = (0, from);
                            while let Some(found) = t.get(at..).and_then(|rest| rest.find(dl.as_str())) {
                                let hit = at + found;
                                if hit > limit {
                                    break;
                                }
                                items.push(text(&t[last..hit]));
                                if include {
                                    items.push(text(&dl));
                                }
                                last = hit + dl.len();
                                at = last;
                            }
                            items.push(text(&t[last..]));
                        }
                    }
                    let id = f.push_list(items);
                    stack.push(Val { tag: 0x28, data: id });
                }
                0x137 => {
                    let end_v = stack.pop().unwrap_or(Val::null());
                    let start_v = stack.pop().unwrap_or(Val::null());
                    let glue_v = stack.pop().unwrap_or(Val::null());
                    let list_v = stack.pop().unwrap_or(Val::null());
                    // Text comes back unchanged (dd.exe); anything else but a list errors.
                    if list_v.tag == 0x06 {
                        stack.push(list_v);
                        continue;
                    }
                    if list_v.tag != 0x28 {
                        return Err("bad text or out of bounds".into());
                    }
                    let out = self.join_list(f, list_v.data, glue_v, start_v, end_v);
                    let id = self.alloc_string(out);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x37 | 0x38 | 0x39 | 0x3a | 0x3b | 0x3c => {
                    let b = stack.pop().unwrap_or(Val::null());
                    let a = stack.pop().unwrap_or(Val::null());
                    if op >= 0x39 {
                        let sym = match op {
                            0x39 => "<",
                            0x3a => ">",
                            0x3b => "<=",
                            _ => ">=",
                        };
                        if let Some(r) = self.call_operator(f, a, sym, b, depth)? {
                            f.flag = self.truthy(&r);
                            stack.push(r);
                            continue;
                        }
                        use super::arith::Compare;
                        match super::arith::compare_rule(a, b) {
                            Some(Compare::Left) => {
                                f.flag = self.truthy(&a);
                                stack.push(a);
                                continue;
                            }
                            Some(Compare::Mismatch) => return Err(self.compare_error(f, a, b)),
                            Some(Compare::Texts) => {
                                let (x, y) = (self.render_val(&a), self.render_val(&b));
                                let t = match op { 0x39 => x < y, 0x3a => x > y, 0x3b => x <= y, _ => x >= y };
                                f.flag = t;
                                stack.push(Val::num(if t { 1.0 } else { 0.0 }));
                                continue;
                            }
                            Some(Compare::Numbers) | None => {}
                        }
                    }
                    let (x, y) = (a.as_f32(), b.as_f32());
                    let t = match op {
                        0x37 => val_eq(&a, &b),
                        0x38 => !val_eq(&a, &b),
                        0x39 => x < y,
                        0x3a => x > y,
                        0x3b => x <= y,
                        _ => x >= y,
                    };
                    f.flag = t;
                    stack.push(Val::num(if t { 1.0 } else { 0.0 }));
                }
                0x3d => {
                    let v = stack.pop().unwrap_or(Val::null());
                    // -A calls A.operator-() with no argument.
                    if let Some(result) = self.call_operator_args(f, v, "-", &[], depth)? {
                        stack.push(result);
                        continue;
                    }
                    if let Some(vec) = vector_of(self, v) {
                        stack.push(push_vector(self, vec.dim, [-vec.x, -vec.y, -vec.z]));
                    } else {
                        stack.push(Val::num(-v.as_f32()));
                    }
                }
                0x43 => {
                    let v = stack.pop().unwrap_or(Val::null());
                    stack.push(self.map_components(v, f32::floor));
                }
                0x44 => {
                    let n = stack.pop().unwrap_or(Val::null()).as_f32();
                    let x = stack.pop().unwrap_or(Val::null()).as_f32();
                    if n == 0.0 {
                        return Err("Division by zero".into());
                    }
                    let r = (x / n + 0.5).floor() * n;
                    stack.push(Val::num(if r.is_nan() { super::pure::DEFAULT_NAN } else { r }));
                }
                0x45 | 0x46 | 0x47 | 0x48 | 0x49 | 0x4a | 0x4b | 0x4c | 0x4d | 0x4e | 0x177 => {
                    last_aug_operand = Some(pc);
                    let var = self.assignment_target(f, decode_var(words, &mut pc))?;
                    let b = stack.pop().unwrap_or(Val::null());
                    f.set_aug_operand(b);
                    // A numeric frame local has no overloaded operator or list mutation hook.
                    // Keep the RHS above for PushEval, including its reference release.
                    if matches!(op, 0x45..=0x47) && b.tag == 0x2a && !self.debug.assign
                        && f.world.region_profile.is_none() && let Var::Local(index) = var
                        && let Some(slot) = f.locals.get_mut(index) && slot.tag == 0x2a
                    {
                        let (x, y) = (slot.as_f32(), b.as_f32());
                        *slot = Val::num(match op { 0x45 => x + y, 0x46 => x - y, _ => x * y });
                        continue;
                    }
                    // For a local ordinary list, scalar append cannot replace its identity.
                    // Keep the local-store release and savefile directory notification.
                    if op == 0x45 && matches!(b.tag, 0x00 | 0x06 | 0x2a)
                        && !self.debug.assign && f.world.region_profile.is_none()
                        && let Var::Local(index) = var && let Some(&list) = f.locals.get(index)
                        && list.tag == 0x28 && self.ordinary_list(list.data)
                        && !f.lists().is_alist(list.data) && !self.list_has_mutation_protocol(list.data)
                    {
                        f.lists().append(list.data, &[b], &[]);
                        self.mark_verbs_list_dirty(list.data);
                        set_var(f, var, list);
                        continue;
                    }
                    self.ensure_overlay_list(f, &var);
                    let static_app_field = matches!(var, Var::Field(_))
                        && f.cache.get().tag == super::appearance::APPEARANCE;
                    let a = if let Var::Field(id) = var
                        && f.cache.get().tag == super::appearance::APPEARANCE
                    {
                        self.appearance_field_owned(f, f.cache.get(), id)
                    } else {
                        get_var(f, &var)
                    };
                    if matches!(op, 0x45 | 0x46 | 0x4a | 0x4b | 0x4c)
                        && a.tag == 0x28
                        && (f.world.vars_proxies.borrow().contains_key(&a.data)
                            || f.world.args_lists.borrow().contains(a.data))
                    {
                        return Err(match op {
                            0x45 | 0x4b => "cannot append to list".into(),
                            _ => "cannot remove from list".into(),
                        });
                    }
                    if matches!(op, 0x45 | 0x46 | 0x4b) && a.tag == 0x28 {
                        let view = f.world.contents.borrow().atom_of_view(a.data);
                        if let Some((owner, kind)) = view {
                            if op == 0x46 {
                                self.dm_sub_inplace(f, a, b);
                            } else if kind == 0x0b {
                                self.add_area_contents(f, owner, b)?;
                            } else {
                                self.add_atom_contents(f, owner, b)?;
                            }
                            // The saved view and the direct field address the same atom.
                            // Storing the view back would replace and replay its contents.
                            continue;
                        }
                    }
                    // `overlays += x` / `|=` / `-=` convert x to appearances (dd.exe).
                    if matches!(op, 0x45 | 0x46 | 0x4a | 0x4b | 0x4c)
                        && a.tag == 0x28
                        && (f.world.vars_proxies.borrow().contains_key(&a.data)
                            || f.world.args_lists.borrow().contains(a.data))
                    {
                        return Err(match op {
                            0x45 | 0x4b => "cannot append to list".into(),
                            _ => "cannot remove from list".into(),
                        });
                    }
                    if matches!(op, 0x45 | 0x46 | 0x4b) && a.tag == 0x28 {
                        let edit = if op == 0x46 {
                            super::appearance::OverlayOp::Remove
                        } else {
                            super::appearance::OverlayOp::Add
                        };
                        if self.overlay_list_edit(f, a.data, edit, b) {
                            continue;
                        }
                    }
                    // `A.filters += filter(...)` stores copies (dd.exe); `-=`
                    // matches by identity, name, type and tag, or parameters.
                    if matches!(op, 0x45 | 0x46) && self.is_filters_var(f, &var) && a.tag == 0x28 {
                        if let Some(owner) = field_target(f) {
                            if op == 0x45 {
                                self.add_filters(f, owner as u32, a, b);
                            } else {
                                self.remove_filters(f, owner as u32, a, b);
                            }
                            continue;
                        }
                    }
                    // A datum's own operator+= (and so on) runs first; its non-null return
                    // value becomes the new A. Without one, operator+ gives A = A + B
                    // (DM reference, operator overloading; tests/probes_diff/lowprio).
                    if a.tag == 0x29 {
                        let symbol = match op {
                            0x45 => "+", 0x46 => "-", 0x47 => "*", 0x48 => "/", 0x49 => "%",
                            0x4a => "&", 0x4b => "|", 0x4c => "^", 0x4d => "<<", 0x4e => ">>", _ => "%%",
                        };
                        if let Some(r) = self.call_operator(f, a, &format!("{symbol}="), b, depth)? {
                            if r.tag != 0x00 && r != a {
                                self.assign(f, var, r, depth)?;
                            }
                            continue;
                        }
                        if let Some(r) = self.call_operator(f, a, symbol, b, depth)? {
                            self.assign(f, var, r, depth)?;
                            continue;
                        }
                    }
                    // Compound bitwise operators are not the binary operator followed by
                    // an assignment: dd.exe rejects a non-number right operand when the
                    // left operand is a number (or null), even though `null | list` is
                    // legal as a binary expression. See tests/probes_diff/nulcompound.
                    let numeric_rhs = matches!(b.tag, 0x2A | 0x00);
                    if op == 0x4a && a.tag == 0x2A && !numeric_rhs {
                        let error = self.arith_error(
                            f, "&=", a, b, &super::arith::Arith::TypeMismatch,
                        ).unwrap_or_else(|| "type mismatch".into());
                        return Err(error);
                    }
                    if op == 0x4b && a.tag != 0x28 && !numeric_rhs {
                        // A null left operand is printed as 0 in this error.
                        let lhs = if a.tag == 0x00 { Val::num(0.0) } else { a };
                        let error = self.arith_error(
                            f, "|=", lhs, b, &super::arith::Arith::TypeMismatch,
                        ).unwrap_or_else(|| "type mismatch".into());
                        return Err(error);
                    }
                    if op == 0x48
                        && let Some(rule) = self.arith_rule("/", a, b)
                    {
                        // `x /= 0` is `Division by zero`, `x /= "a"` and `x /= null`
                        // `Undefined operation`, `null /= x` 0 (dd.exe).
                        if let Some(error) = self.arith_error(f, "/=", a, b, &rule) {
                            return Err(error);
                        }
                        if let super::arith::Arith::Value(v) = rule {
                            self.assign(f, var, v, depth)?;
                            continue;
                        }
                    }
                    // Matrices and vectors: the same result as the binary operator, stored
                    // in the variable (a vector is a value, so an alias keeps the old one).
                    if matches!(op, 0x45..=0x48) {
                        let symbol = match op { 0x45 => "+", 0x46 => "-", 0x47 => "*", _ => "/" };
                        if (a.tag == 0x29 || b.tag == 0x29)
                            && let Some(result) = self.matrix_arith(f, symbol, a, b)
                        {
                            self.assign(f, var, result?, depth)?;
                            continue;
                        }
                        if let Some(result) = self.vector_arith(symbol, a, b) {
                            // dd.exe changes the vector itself: an alias sees the result.
                            let mut vectors = self.world.vectors.borrow_mut();
                            let computed = vectors[result.data as usize];
                            vectors[a.data as usize] = computed;
                            continue;
                        }
                    }
                    if matches!(op, 0x49 | 0x177) {
                        let symbol = if op == 0x49 { "%=" } else { "%%=" };
                        let probe = if op == 0x49 { "%" } else { "%%" };
                        if let Some(rule) = self.arith_rule(probe, a, b) {
                            if let Some(error) = self.arith_error(f, symbol, a, b, &rule) {
                                return Err(error);
                            }
                        }
                    }
                    if self.debug.assign && self.copy_seen.get() < 600 {
                        if let Some(pp) = self.proc_paths.get(self.exec.cur_proc.get()) {
                            if pp.ends_with("/datum/controller/master/Initialize") {
                                self.copy_seen.set(self.copy_seen.get() + 1);
                                eprintln!("[aug] here={} op={:x}", here, op);
                            }
                        }
                    }
                    let image_list = if matches!(op, 0x45 | 0x46 | 0x4b) && a.tag == 0x28 {
                        self.client_image_list_owner(a.data).map(|_| a.data)
                    } else {
                        None
                    };
                    if let Some(list) = image_list {
                        // dd.exe's special list mutates in place. The generic
                        // assign below would call `assign_client_images`, cutting
                        // the whole list and re-adding it: `images |= message`
                        // becomes Add, Remove, Add and re-creates an old message.
                        if op == 0x46 {
                            self.client_images_remove(f, list, b);
                        } else {
                            self.client_images_add(f, list, b)?;
                        }
                        continue;
                    }
                    let r = if op == 0x45 {
                        self.dm_add_inplace(f, a, b)
                    } else if op == 0x46 {
                        self.dm_sub_inplace(f, a, b)
                    } else if op == 0x4a {
                        self.dm_band(f, a, b)
                    } else if op == 0x4b {
                        self.dm_bor(f, a, b)
                    } else if op == 0x4c && self.vis_toggle_value(a, b) {
                        a
                    } else if op == 0x4c && a.tag == 0x28 && !f.lists().is_alist(a.data) {
                        self.list_xor_inplace(f, a, b)
                    } else {
                        let (x, y) = (a.as_f32(), b.as_f32());
                        match op {
                            0x46 => Val::num(x - y),
                            0x47 => Val::num(x * y),
                            0x48 => Val::num(x / y),
                            // %= works on integers (dd.exe: 5.5 %= 2 is 1); %%= is an
                            // exact fmod that keeps the dividend's sign.
                            0x49 => int_mod(x, y),
                            0x177 => {
                                let r = x % y;
                                Val::num(if r.is_nan() { super::pure::DEFAULT_NAN } else { r })
                            }
                            0x4a => Val::num(super::pure::bit_op("&", x, y, true)),
                            0x4b => Val::num(super::pure::bit_op("|", x, y, true)),
                            0x4c => Val::num(super::pure::bit_op("^", x, y, true)),
                            0x4d => Val::num(super::pure::bit_op("<<", x, y, true)),
                            _ => Val::num(super::pure::bit_op(">>", x, y, true)),
                        }
                    };
                    // In-place list compound ops on a static appearance's temporary
                    // copy list (e.g. `app:overlays += x`) mutate and discard the copy
                    // without assigning back to the immutable appearance (dd.exe).
                    if !(static_app_field && a.tag == 0x28 && r == a) {
                        self.assign(f, var, r, depth)?;
                    }
                }
                0x22 => {
                    // rand() is [0, 1); rand(H) is int(r * (H + 1)), 0 through H.
                    let n = stack.pop().unwrap_or(Val::null());
                    if let Some(value) = self.generator_rand(f, n) {
                        stack.push(value);
                        continue;
                    }
                    if n.tag == 0x00 {
                        // 24 bits: the top of the next output over 2^24.
                        let bits = self.rng.borrow_mut().next_u32() >> 8;
                        stack.push(Val::num(bits as f32 / 16_777_216.0));
                    } else {
                        // RandFloat is the same 24-bit draw; add 1 in float and convert
                        // like dd.exe instead of truncating the bound first.
                        let r = (self.rng.borrow_mut().next_u32() >> 8) as f32 / 16_777_216.0;
                        let hi = n.as_f32();
                        stack.push(Val::num(trunc_to_i32(r * (hi + 1.0)) as f32));
                    }
                }
                0x0cd => {
                    let pid = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let lst = stack.pop().unwrap_or(Val::null());
                    let argv = self.bind_arglist(pid, lst, f)?;
                    let r = self.call_frame(pid, argv, depth + 1, Val::null(), f)?;
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    stack.push(r);
                }
                0x6f | 0x70 | 0x132 | 0x133 | 0x14f | 0x150 | 0x153 | 0x154 => {
                    let end_v = stack.pop().unwrap_or(Val::null());
                    let start_v = stack.pop().unwrap_or(Val::null());
                    let needle_v = stack.pop().unwrap_or(Val::null());
                    let hay_v = stack.pop().unwrap_or(Val::null());
                    // A /regex needle wins over the plain-text search in both the
                    // byte and the _char forms (dd.exe: findtext_char("abcabc",
                    // regex("b"), 3) is 5).
                    if matches!(op, 0x6f | 0x70 | 0x14f | 0x150) && self.regex_store.contains(needle_v) {
                        stack.push(self.regex_find(f, needle_v, hay_v, start_v, end_v, op >= 0x14f)?);
                        continue;
                    }
                    // Bytes, or characters for the _char forms; findtext/findlasttext and
                    // their _char forms fold ASCII case.
                    let hay = if hay_v.tag == 0x06 { self.string_of(hay_v.data) } else { String::new() };
                    let needle = if needle_v.tag == 0x06 { self.string_of(needle_v.data) } else { String::new() };
                    let fold = matches!(op, 0x6f | 0x132 | 0x14f | 0x153);
                    let last = matches!(op, 0x132 | 0x133 | 0x153 | 0x154);
                    // A null Start is the default: 1 forward, the end backward.
                    let start = if start_v.tag == 0x00 { i64::from(!last) } else { start_v.as_f32() as i64 };
                    let end = if end_v.tag == 0x00 { 0 } else { end_v.as_f32() as i64 };
                    let is_char_form = matches!(op, 0x14f | 0x150 | 0x153 | 0x154);
                    // The byte forms report byte offsets; when a UTF-8 operand forces
                    // DD's codepoint matcher, search folded characters and translate
                    // the matched character index back to a byte position.
                    if fold && !is_char_form && start_v.tag == 0x00 && end_v.tag == 0x00
                        && (!hay.is_ascii() || !needle.is_ascii())
                    {
                        let folded = |c: char| {
                            let mut lower = c.to_lowercase();
                            let first = lower.next().unwrap_or(c);
                            if lower.next().is_none() { first } else { c }
                        };
                        let hay_units: Vec<u32> = hay.chars().map(|c| folded(c) as u32).collect();
                        let needle_units: Vec<u32> = needle.chars().map(|c| folded(c) as u32).collect();
                        let pos = super::text::find_units(&hay_units, &needle_units, start, end, last);
                        let byte = if pos == 0 {
                            0
                        } else {
                            hay.char_indices().nth(pos - 1).map_or(0, |(i, _)| i + 1)
                        };
                        stack.push(Val::num(byte as f32));
                        continue;
                    }
                    let units = |t: &str| -> Vec<u32> {
                        if is_char_form {
                            t.chars()
                                .map(|c| {
                                    let folded_char = if fold {
                                        // ASCII-only strings keep the byte matcher's
                                        // fast path; a non-ASCII operand folds like the
                                        // engine's codepoint case table.
                                        let mut lower = c.to_lowercase();
                                        let first = lower.next().unwrap_or(c);
                                        if lower.next().is_none() { first } else { c }
                                    } else {
                                        c
                                    };
                                    folded_char as u32
                                })
                                .collect()
                        } else {
                            t.bytes().map(|b| u32::from(if fold { b.to_ascii_lowercase() } else { b })).collect()
                        }
                    };
                    let pos = super::text::find_units(&units(&hay), &units(&needle), start, end, last);
                    stack.push(Val::num(pos as f32));
                }
                0x02 => {
                    let pid = *words.get(pc).unwrap_or(&0);
                    pc += 1;
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let argv = pop_arguments(stack, argc);
                    let pat = self.string_raw.get(pid as usize).map(Vec::as_slice).unwrap_or_default();
                    let out = self.format_in(f, pat, &argv, depth)?;
                    self.push_generated_text(out, words, &mut pc, &mut budget, pair && _operands.is_none(), f, stack, &mut temporary_argument);
                }
                // `f["key"] << value` stores into a savefile rather than
                // emitting output.
                0x03 => {
                    let slot = self.take_savefile_slot(f, stack.len().saturating_sub(2));
                    let value = stack.pop().unwrap_or(Val::null());
                    let target = stack.pop().unwrap_or(Val::null());
                    if let Some((savefile, key)) = slot {
                        self.savefile_write(f, savefile, &key, value, depth)?;
                        continue;
                    }
                    // `F << value` writes into the savefile's current buffer.
                    if self.is_savefile(target) {
                        self.savefile_output(f, target.data, value, depth)?;
                        continue;
                    }
                    // Datum `operator<<` overload intercepts output form (`b << v`).
                    if target.tag == 0x29 && self.call_operator(f, target, "<<", value, depth)?.is_some() {
                        continue;
                    }
                    // `target << sound(...)` plays a sound; it is not text.
                    // Rendering the value here produced the literal "/sound" in
                    // chat, because the built-in datum stringifies to its path.
                    if self.is_sound_datum(value) {
                        if let Some(fields) = self.sound_fields(value) {
                            if let Some(clients) = self.wire_targets(&target) {
                                self.outbound
                                    .borrow_mut()
                                    .push(Outbound::Sound { clients, sound: fields });
                            }
                        }
                        continue;
                    }
                    if self.is_image_value(f, value) {
                        self.output_image(f, target, value)?;
                        continue;
                    }
                    // A file value is a resource handle, not text: a sound file
                    // plays, any other file is pushed to the client.
                    if value.tag == 0x27 || value.tag == 0x0c {
                        self.output_file(target, value);
                        continue;
                    }
                    self.output(target, &self.render_val(&value))?;
                }
                // `value >> f["key"]` reads a savefile entry and pushes it.
                // `Read` (0xAF) consumes the source the `Index` produced.
                0xaf => {
                    let slot = self.take_savefile_slot(f, stack.len().saturating_sub(1));
                    let source = stack.pop().unwrap_or(Val::null());
                    let value = match slot {
                        Some((savefile, key)) => self.savefile_read(f, savefile, &key, depth)?,
                        // `F >> var` reads the next value of the current buffer.
                        None if self.is_savefile(source) => self.savefile_input(f, source.data, depth)?,
                        None => Val::null(),
                    };
                    stack.push(value);
                }
                0x04 => {
                    let pid = *words.get(pc).unwrap_or(&0);
                    pc += 1;
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let argv = pop_arguments(stack, argc);
                    let target = stack.pop().unwrap_or(Val::null());
                    let pat = self.string_raw.get(pid as usize).map(Vec::as_slice).unwrap_or_default();
                    let out = self.format_in(f, pat, &argv, depth)?;
                    if self.has_operator(target, "<<") {
                        let arg = Val { tag: 0x06, data: self.alloc_string(out) };
                        self.call_operator(f, target, "<<", arg, depth)?;
                        continue;
                    }
                    self.output(target, &out)?;
                }
                0x71 | 0x72 | 0x73 => {
                    if op == 0x71 {
                        // CmpText is `2 -> 1, flag`: it sets the test flag and
                        // LEAVES the lower operand on the stack. The compiler
                        // chains `a, b, CmpText, Jz end, c, CmpText, Pop, GetFlag`,
                        // so popping both and pushing a number corrupted that
                        // chain and made cmptext() report every pair unequal.
                        let b = stack.pop().unwrap_or(Val::null());
                        let a = stack.last().copied().unwrap_or(Val::null());
                        let eq = self.string_of(a.data).to_lowercase()
                            == self.string_of(b.data).to_lowercase();
                        f.flag = eq;
                    } else {
                        let argc = *words.get(pc).unwrap_or(&0) as usize;
                        pc += 1;
                        let mut vals: Vec<String> = Vec::with_capacity(argc);
                        for _ in 0..argc {
                            let v = stack.pop().unwrap_or(Val::null());
                            let mut t = self.string_of(v.data);
                            if op == 0x72 {
                                t = t.to_lowercase();
                            }
                            vals.push(t);
                        }
                        vals.reverse();
                        let mut out = 0.0;
                        if vals.len() >= 2 {
                            let mut asc = true;
                            let mut desc = true;
                            for i in 0..vals.len() - 1 {
                                match vals[i].cmp(&vals[i + 1]) {
                                    std::cmp::Ordering::Less => desc = false,
                                    std::cmp::Ordering::Greater => asc = false,
                                    std::cmp::Ordering::Equal => {
                                        asc = false;
                                        desc = false;
                                    }
                                }
                            }
                            out = if asc { 1.0 } else if desc { -1.0 } else { 0.0 };
                        }
                        stack.push(Val::num(out));
                    }
                }
                0x31 | 0x32 => {
                    // log(x) / log(base, x): x <= 0, base <= 0 and base 1 are runtime
                    // errors; NaN passes through.
                    let x = stack.pop().unwrap_or(Val::null()).as_f32();
                    let num = |n: f32| self.render_val(&Val::num(n));
                    let r = if op == 0x31 {
                        if x <= 0.0 {
                            return Err(format!("log({}) is not computable", num(x)));
                        }
                        x.ln()
                    } else {
                        let base = stack.pop().unwrap_or(Val::null()).as_f32();
                        if x <= 0.0 || base <= 0.0 || base == 1.0 {
                            return Err(format!("log({},{}) is not computable", num(base), num(x)));
                        }
                        x.ln() / base.ln()
                    };
                    stack.push(Val::num(r));
                }
                0x7a => {
                    let mut k = pc;
                    let n_ranges = *words.get(k).unwrap_or(&0) as usize;
                    k += 1;
                    let mut ranges: Vec<(f32, f32, usize)> = Vec::with_capacity(n_ranges.min(1024));
                    for _ in 0..n_ranges {
                        let lo = decode_value_val(words, &mut k);
                        let hi = decode_value_val(words, &mut k);
                        let label = *words.get(k).unwrap_or(&0) as usize;
                        k += 1;
                        ranges.push((lo.as_f32(), hi.as_f32(), label));
                    }
                    let n_exact = *words.get(k).unwrap_or(&0) as usize;
                    k += 1;
                    let mut exact: Vec<(Val, usize)> = Vec::with_capacity(n_exact.min(2048));
                    for _ in 0..n_exact {
                        let v = remap_mob_type(decode_value_val(words, &mut k), self.mob_classes);
                        let label = *words.get(k).unwrap_or(&0) as usize;
                        k += 1;
                        exact.push((v, label));
                    }
                    let default = *words.get(k).unwrap_or(&0) as usize;
                    let subject = stack.pop().unwrap_or(Val::null());
                    let x = subject.as_f32();
                    let mut target = default;
                    let mut hit = false;
                    if subject.tag == 0x2A {
                        for (lo, hi, label) in &ranges {
                            if x >= *lo && x <= *hi {
                                target = *label;
                                hit = true;
                                break;
                            }
                        }
                    }
                    if !hit {
                        for (v, label) in &exact {
                            if val_eq(&subject, v) {
                                target = *label;
                                break;
                            }
                        }
                    }
                    pc = target;
                }
                // `target << link(url)`: s2c 0x0079 with the url text.
                0x07 => {
                    let url = stack.pop().unwrap_or(Val::null());
                    let target = stack.pop().unwrap_or(Val::null());
                    if let Some(clients) = self.wire_targets(&target) {
                        let body = super::super::net::messages::link(&self.wire_text(url));
                        self.outbound.borrow_mut().push(Outbound::Frame {
                            clients,
                            typ: super::super::net::messages::S2C_LINK,
                            body,
                        });
                    }
                }
                // `target << ftp(file, name)` (mode 0) and `target << run(file)`
                // (mode 1): a FileSender push with `##action=ftp` / `run`.
                0x08 | 0x09 => {
                    let name = if op == 0x08 { stack.pop().unwrap_or(Val::null()) } else { Val::null() };
                    let file = stack.pop().unwrap_or(Val::null());
                    let target = stack.pop().unwrap_or(Val::null());
                    // DD takes null, text, cache files, file paths, savefile-like
                    // datums and icons; numbers and lists are "bad file".
                    if matches!(file.tag, 0x2a | 0x28) {
                        return Err("bad file".into());
                    }
                    if !matches!(file.tag, 0x00 | 0x06 | 0x0c | 0x27) {
                        eprintln!(
                            "[rustyond] {} of a {:#x} value is not sent (only files and cache resources)",
                            if op == 0x08 { "ftp()" } else { "run()" },
                            file.tag
                        );
                    } else if file.tag != 0x00
                        && let Some(clients) = self.wire_targets(&target)
                    {
                        let params = if op == 0x08 { "##action=ftp" } else { "##action=run" };
                        let name = (name.tag == 0x06).then(|| self.string_of(name.data));
                        self.queue_file_send(clients, file, name, params.to_owned());
                    }
                }
                0x0c => {
                    let v = stack.pop().unwrap_or(Val::null());
                    if v.tag == 0x29 {
                        self.delete_object(f, v, depth)?;
                        // Clearing the object's fields can make dependents zero;
                        // run their `Del()` before this proc returns.
                        self.settle_zero_queue_in_frame(f, stack);
                    } else if v == WORLD {
                        // `del world` is ShutdownWorld: deferred, the proc carries on.
                        self.request_shutdown();
                    } else if let Some((owner, side)) = self.vis_view(v) {
                        // DD clears both sides and leaves previously held view handles live.
                        self.vis_clear(owner, side);
                    } else if v.tag == 0x28 && self.list_has_mutation_protocol(v.data) {
                        self.list_method("Cut", v.data, &[], f)?;
                    } else if v.tag == 0x28 && self.lists().is_alist(v.data) {
                        return Err("bad del".into());
                    } else if v.tag == 0x28 && self.ordinary_list(v.data) {
                        // A killed list drops its item/assoc buffers immediately.
                        // The id is not recycled, so stale values and weakrefs
                        // keep their meaning.
                        self.lists().kill(v.data);
                        self.scrub_deleted_refs(&[v]);
                        self.settle_zero_queue_in_frame(f, stack);
                    } else if v.tag == PIXELS {
                        if self.delete_icon(v.data) {
                            self.exec.record_hard_deletes(&[v]);
                            self.scrub_untracked_refs(|val| val == v);
                        }
                    } else if matches!(v.tag, 0x06 | 0x2A | 0x20 | 0x08..=0x0B) {
                        // del of a number, text or typepath (OPCODES 0x00c; dd.exe,
                        // probe `worldfix`).
                        return Err("bad del".into());
                    }
                }
                0xf6 => {
                    let b = stack.pop().unwrap_or(Val::null());
                    let a = stack.pop().unwrap_or(Val::null());
                    let target = self.type_class_id(b).or_else(|| {
                        if b.tag == 0x29 {
                            f.heap().class_of(b.data).map(|class| class as usize)
                        } else {
                            None
                        }
                    });
                    let mut ci = self.type_class_id(a);
                    let mut ok = false;
                    if target.is_some() {
                        for _ in 0..64 {
                            let Some(current) = ci else { break };
                            if Some(current) == target {
                                ok = true;
                                break;
                            }
                            let p = *self.world.class_parents.get(current).unwrap_or(&0xFFFF);
                            if p == 0xFFFF || p as usize >= self.class_paths.len() {
                                break;
                            }
                            ci = Some(p as usize);
                        }
                    }
                    stack.push(Val::num(if ok { 1.0 } else { 0.0 }));
                }
                0x16c => {
                    let v = stack.pop().unwrap_or(Val::null());
                    f.flag = v.tag == 0x2a && v.as_f32().is_nan();
                }
                0xbb => {
                    let b = stack.pop().unwrap_or_else(Val::null).as_f32();
                    let g = stack.pop().unwrap_or_else(Val::null).as_f32();
                    let r = stack.pop().unwrap_or_else(Val::null).as_f32();
                    let comp = |v: f32| -> u8 {
                        let t = v.trunc();
                        if t.is_nan() { 0 } else { t.clamp(0.0, 255.0) as u8 }
                    };
                    let text = format!("#{:02x}{:02x}{:02x}", comp(r), comp(g), comp(b));
                    let id = self.alloc_string(text);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x57 => {
                    let sides = stack.pop().unwrap_or_else(Val::null).as_f32();
                    let dice = stack.pop().unwrap_or_else(Val::null).as_f32();
                    stack.push(Val::num(roll_dice(self, dice, sides)));
                }
                0x5f => {
                    let v = stack.pop().unwrap_or(Val::null());
                    let text = if v.tag == 0x06 {
                        self.string_of(v.data)
                    } else {
                        self.render_val(&v)
                    };
                    let n = roll_text(self, &text)?;
                    stack.push(Val::num(n));
                }
                0x129 => {
                    let object = stack.pop().unwrap_or_else(Val::null);
                    self.null_animate_op(f, object)?;
                    stack.push(Val::null());
                }
                0x56 => {
                    let digits = stack.pop().unwrap_or_else(Val::null).as_f32();
                    let x = stack.pop().unwrap_or(Val::null());
                    let text = if x.tag == 0x2a {
                        format_sigfigs(x.as_f32(), digits)
                    } else {
                        "0".to_string()
                    };
                    self.push_generated_text(text, words, &mut pc, &mut budget, pair && _operands.is_none(), f, stack, &mut temporary_argument);
                }
                0x17c => {
                    let pairs = *words.get(pc).ok_or("missing NewAlist pair count")? as usize;
                    pc += 1;
                    let mut entries: Vec<(Val, Val)> = Vec::with_capacity(pairs);
                    for _ in 0..pairs {
                        let value = stack.pop().unwrap_or_else(Val::null);
                        let key = stack.pop().unwrap_or_else(Val::null);
                        entries.push((key, value));
                    }
                    entries.reverse();
                    // An alist is the tree alone, so it iterates in key order; a repeated key
                    // keeps the last value.
                    let lists = f.lists();
                    let id = lists.create(Vec::new(), true);
                    for (key, value) in entries {
                        lists.set(id, key, value);
                    }
                    stack.push(Val { tag: 0x28, data: id });
                }
                0xc0 => {
                    let fmtv = stack.pop().unwrap_or(Val::null());
                    let t = stack.pop().unwrap_or(Val::null());
                    let fmt_text = if fmtv.tag == 0x06 { self.string_of(fmtv.data) } else { String::new() };
                    let out = format_time_text(
                        if fmt_text.is_empty() { None } else { Some(fmt_text.as_str()) },
                        t,
                        None,
                    );
                    let id = self.alloc_string(out);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x180 => {
                    let count = *words.get(pc).ok_or("missing NewVector arg count")? as usize;
                    pc += 1;
                    let mut args: Vec<Val> = Vec::with_capacity(count);
                    for _ in 0..count {
                        args.push(stack.pop().unwrap_or_else(Val::null));
                    }
                    args.reverse();
                    let mut coords = [0.0f32; 3];
                    for (i, v) in args.iter().take(3).enumerate() {
                        coords[i] = v.as_f32();
                    }
                    let dim = (count.clamp(2, 3)) as u8;
                    stack.push(push_vector(self, dim, coords));
                }
                0x167 => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    if argc == 0 {
                        stack.push(Val::null());
                        continue;
                    }
                    let mut args = Vec::with_capacity(argc);
                    for _ in 0..argc {
                        args.push(stack.pop().unwrap_or_else(Val::null));
                    }
                    args.reverse();
                    let value = args[0];
                    let flags = args.get(1).map_or(0, |v| v.as_f32() as i64);
                    let text = self.json_encode_with_flags(f, &value, flags)?;
                    let id = self.alloc_string(text);
                    stack.push(Val { tag: 0x06, data: id });
                }
                0x2e => {
                    let pid = self.exec.cur_proc.get();
                    let r = self.call_frame(pid, Vec::new(), depth + 1, f.src, f)?;
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    stack.push(r);
                }
                0x2f => {
                    let argc = *words.get(pc).ok_or("missing CallSelfArgs count")? as usize;
                    pc += 1;
                    let arglist = (argc == u16::MAX as usize).then(|| stack.pop().unwrap_or_else(Val::null));
                    let argv = if let Some(list) = arglist {
                        self.bind_arglist(self.exec.cur_proc.get(), list, f)?
                    } else {
                        let mut args: Vec<Val> = (0..argc).map(|_| stack.pop().unwrap_or_else(Val::null)).collect();
                        args.reverse();
                        args
                    };
                    let pid = self.exec.cur_proc.get();
                    let r = self.call_frame(pid, argv, depth + 1, f.src, f)?;
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    stack.push(r);
                }
                // browse_rsc: `target << browse_rsc(file, name)`; stack is target, file, name.
                0x027 => {
                    let name = stack.pop().unwrap_or(Val::null());
                    let file = stack.pop().unwrap_or(Val::null());
                    let target = stack.pop().unwrap_or(Val::null());
                    if let Some(clients) = self.wire_targets(&target) {
                        let data = self.file_bytes(file).map(|bytes| bytes.to_vec()).unwrap_or_default();
                        if data.is_empty() {
                            eprintln!("[browse_rsc] missing file {}", self.render_val(&file));
                        } else {
                            let mut name = self.wire_text(name);
                            if name.is_empty() {
                                let path = self.render_val(&file);
                                name = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_string();
                            }
                            self.outbound.borrow_mut().push(Outbound::BrowseRsc { clients, data, name });
                        }
                    }
                }
                // browse: `target << browse(body)`; stack is target, body.
                0x0aa => {
                    let body = stack.pop().unwrap_or(Val::null());
                    let target = stack.pop().unwrap_or(Val::null());
                    self.queue_browse(target, body, Val::null());
                }
                // browse with options: `target << browse(body, options)`; stack is target, body, options.
                0x0ab => {
                    let options = stack.pop().unwrap_or(Val::null());
                    let body = stack.pop().unwrap_or(Val::null());
                    let target = stack.pop().unwrap_or(Val::null());
                    self.queue_browse(target, body, options);
                }
                // winoutput: `target << output(text, control)`; stack is target, text, control.
                0x10b => {
                    let control = stack.pop().unwrap_or(Val::null());
                    let text = stack.pop().unwrap_or(Val::null());
                    let target = stack.pop().unwrap_or(Val::null());
                    self.queue_output(target, text, control);
                }
                // winset(player, control, params); stack is player, control, params.
                0x10c => {
                    let params = stack.pop().unwrap_or(Val::null());
                    let control = stack.pop().unwrap_or(Val::null());
                    let player = stack.pop().unwrap_or(Val::null());
                    let params = self.winset_text(f, params)?;
                    self.queue_winset(player, control, || params);
                }
                // winclone(player, window_name, clone_name): s2c 0x00b1
                // [template][clone]; the client builds the clone.
                0x10e => {
                    let clone = stack.pop().unwrap_or(Val::null());
                    let window = stack.pop().unwrap_or(Val::null());
                    let player = stack.pop().unwrap_or(Val::null());
                    // DD resolves `player` to one client link (a /client or a
                    // mob with one); anything else is "bad client".
                    let Some(client) = self.player_client(&player) else {
                        return Err("bad client".into());
                    };
                    {
                        let clients = vec![client];
                        let body = super::super::net::messages::winclone(&self.wire_text(window), &self.wire_text(clone));
                        self.outbound.borrow_mut().push(Outbound::Frame {
                            clients,
                            typ: super::super::net::messages::S2C_WINCLONE,
                            body,
                        });
                    }
                }
                // winshow(player, window, show=1): s2c 0x00b2 [window][show u8].
                // stack is player, window, show.
                0x10f => {
                    let show = stack.pop().unwrap_or(Val::null());
                    let window = stack.pop().unwrap_or(Val::null());
                    let player = stack.pop().unwrap_or(Val::null());
                    let visible = if show.tag == 0x00 {
                        1.0
                    } else if show.tag == 0x2a {
                        show.as_f32()
                    } else {
                        // A non-number is false by DM truthiness.
                        if self.truthy(&show) { 1.0 } else { 0.0 }
                    };
                    let Some(client) = self.player_client(&player) else {
                        return Err("bad client".into());
                    };
                    {
                        let clients = vec![client];
                        let body = super::super::net::messages::winshow(&self.wire_text(window), visible != 0.0);
                        self.outbound.borrow_mut().push(Outbound::Frame {
                            clients,
                            typ: super::super::net::messages::S2C_WINSHOW,
                            body,
                        });
                    }
                }
                // The query goes out and the proc parks until the client's 0x00a9
                // reply resolves it, exactly like sleep parks on the tick loop.
                0x10d => {
                    let params = stack.pop().unwrap_or(Val::null());
                    let control = stack.pop().unwrap_or(Val::null());
                    let player = stack.pop().unwrap_or(Val::null());
                    let client = match self.wire_targets(&player) {
                        Some(clients) if clients.len() == 1
                            && !self.world.clients_in_new_pre_parent.borrow().contains(&clients[0]) => Some(clients[0]),
                        _ => None,
                    };
                    match client {
                        Some(client) => {
                            let req = self.winget_next.get() + 1;
                            self.winget_next.set(req);
                            self.outbound.borrow_mut().push(Outbound::WinGet {
                                client,
                                control: self.wire_text(control),
                                prop: self.wire_text(params),
                                req,
                                flag: 0,
                            });
                            self.pending.borrow_mut().push(TaskState {
                                frames: vec![Cont {
                                    code: CodeRef::capture(self, f.proc_index, words),
                                    pc,
                                    stack: stack.clone(),
                                    f: f.parked(),
                                    proc: self.exec.cur_proc.get(),
                                    action: ResumeAction::None, hook: None, stat_cycle: None,
                                }],
                                wake: u64::MAX,
                                winget: Some(req),
                                prompt: None,
                            });
                            return Ok(Outcome::Yielded);
                        }
                        None => stack.push(Val { tag: 0x06, data: self.alloc_string(String::new()) }),
                    }
                }
                // winexists(player, control); stack is player, control. Rides the
                // same 0x00a9 query as winget with an empty prop and flag 1;
                // the reply is the control's type string and parks the proc.
                0x118 => {
                    let control = stack.pop().unwrap_or(Val::null());
                    let player = stack.pop().unwrap_or(Val::null());
                    let client = match self.wire_targets(&player) {
                        Some(clients) if clients.len() == 1
                            && !self.world.clients_in_new_pre_parent.borrow().contains(&clients[0]) => Some(clients[0]),
                        _ => None,
                    };
                    match client {
                        Some(client) => {
                            let req = self.winget_next.get() + 1;
                            self.winget_next.set(req);
                            self.outbound.borrow_mut().push(Outbound::WinGet {
                                client,
                                control: self.wire_text(control),
                                prop: String::new(),
                                req,
                                flag: 1,
                            });
                            self.pending.borrow_mut().push(TaskState {
                                frames: vec![Cont {
                                    code: CodeRef::capture(self, f.proc_index, words),
                                    pc,
                                    stack: stack.clone(),
                                    f: f.parked(),
                                    proc: self.exec.cur_proc.get(),
                                    action: ResumeAction::None, hook: None, stat_cycle: None,
                                }],
                                wake: u64::MAX,
                                winget: Some(req),
                                prompt: None,
                            });
                            return Ok(Outcome::Yielded);
                        }
                        None => stack.push(Val { tag: 0x06, data: self.alloc_string(String::new()) }),
                    }
                }
                // alert(recipient, message, title, button1, button2, button3).
                // Stack bottom→top: recipient, message, title, button1..3. Parks
                // until the client answers 0x0092 with the chosen button.
                0x018 => {
                    let b3 = stack.pop().unwrap_or_else(Val::null);
                    let b2 = stack.pop().unwrap_or_else(Val::null);
                    let b1 = stack.pop().unwrap_or_else(Val::null);
                    let title = stack.pop().unwrap_or_else(Val::null);
                    let message = stack.pop().unwrap_or_else(Val::null);
                    let recipient = stack.pop().unwrap_or_else(Val::null);
                    // The first button slot is normalized before sending: a null, a
                    // false number or empty text becomes the default "OK". Slots are
                    // kept in fixed positions; empty later slots are not dropped.
                    let b1_text = if b1.tag == 0x00
                        || (b1.tag == 0x2A && b1.as_f32() == 0.0)
                        || (b1.tag == 0x06 && self.string_of(b1.data).is_empty())
                    {
                        "OK".to_string()
                    } else {
                        self.wire_text(b1)
                    };
                    let buttons = vec![b1_text.clone(), self.wire_text(b2), self.wire_text(b3)];
                    match self.prompt_client(&recipient, f) {
                        Some(client) => {
                            let id = self.winget_next.get() + 1;
                            self.winget_next.set(id);
                            self.outbound.borrow_mut().push(Outbound::AlertRequest {
                                client, id,
                                message: self.wire_text(message),
                                title: self.wire_text(title),
                                buttons,
                            });
                            self.pending.borrow_mut().push(TaskState {
                                frames: vec![Cont {
                                    code: CodeRef::capture(self, f.proc_index, words), pc,
                                    stack: stack.clone(), f: f.parked(),
                                    proc: self.exec.cur_proc.get(), action: ResumeAction::None, hook: None, stat_cycle: None,
                                }],
                                wake: u64::MAX, winget: None,
                                prompt: Some(PromptWait {
                                    id, choices: Vec::new(),
                                }),
                            });
                            return Ok(Outcome::Yielded);
                        }
                        None => {
                            // No client to ask: answer with the normalized first slot.
                            stack.push(Val { tag: 0x06, data: self.alloc_string(b1_text) });
                        }
                    }
                }
                // input() / inputColor(). Operands: mask, filter, filter_kind.
                // Stack bottom→top: [in_list,] recipient, message, title, default.
                // The `in` value is present when filter_kind is 0x40. Parks until
                // the client answers 0x0062; the net loop handles 0x0064/0x0063
                // for in-list choice expansion and resolution.
                0x0c1 | 0x0c6 => {
                    let mut mask = *words.get(pc).unwrap_or(&0);
                    let filter = *words.get(pc + 1).unwrap_or(&0) as u8;
                    let filter_kind = *words.get(pc + 2).unwrap_or(&0) as u8;
                    pc += 3;
                    if op == 0x0c6 { mask |= 0x020000; } // kInputColor

                    let default = stack.pop().unwrap_or_else(Val::null);
                    // When the compiler left only the flag bits, dd.exe infers the
                    // prompt type from the default value's DM type. The null fallback
                    // (text) applies only when the whole word is zero, so explicit
                    // `as null` (0x80) is preserved.
                    if (mask & !0x1080) == 0 && filter_kind != 0x40 {
                        mask |= match default.tag {
                            0x0A => 0x20, // turf
                            0x09 => 0x02, // obj
                            0x08 => 0x01, // mob
                            0x0B => 0x100, // area
                            0x06 => 0x04, // text
                            0x2A => 0x08, // number
                            0x00 if mask == 0 => 0x04,
                            _ => 0,
                        };
                    }
                    let title = stack.pop().unwrap_or_else(Val::null);
                    let message = stack.pop().unwrap_or_else(Val::null);
                    let recipient = stack.pop().unwrap_or_else(Val::null);
                    let in_list = if filter_kind == 0x40 {
                        Some(stack.pop().unwrap_or_else(Val::null))
                    } else { None };

                    let list_items = in_list.map(|v| {
                        if v.tag == 0x28 { f.list_items(v.data) } else { vec![v] }
                    }).unwrap_or_default();
                    // DD returns a tag-0x22 sentinel for an empty prompt list;
                    // PromptCheck turns it into the `empty prompt list` error.
                    if in_list.is_some() && list_items.is_empty() && (mask & 0x04) == 0 {
                        stack.push(Val { tag: 0x22, data: 0 });
                    } else {
                        let choices: Vec<(String, u8, u32, Val)> = list_items.iter().map(|v| {
                            let (kind, value) = self.input_choice_wire(v);
                            (self.prompt_choice_text(v), kind, value, *v)
                        }).collect();
                        match self.prompt_client(&recipient, f) {
                            Some(client) => {
                                let id = self.winget_next.get() + 1;
                                self.winget_next.set(id);
                                self.outbound.borrow_mut().push(Outbound::InputPrompt {
                                    client, id,
                                    title: self.wire_text(title),
                                    default: self.wire_text(default),
                                    message: self.wire_text(message),
                                    mask, filter, filter_kind,
                                    choices: choices.clone(),
                                });
                                self.pending.borrow_mut().push(TaskState {
                                    frames: vec![Cont {
                                        code: CodeRef::capture(self, f.proc_index, words), pc,
                                        stack: stack.clone(), f: f.parked(),
                                        proc: self.exec.cur_proc.get(), action: ResumeAction::None, hook: None, stat_cycle: None,
                                    }],
                                    wake: u64::MAX, winget: None,
                                    prompt: Some(PromptWait {
                                        id,
                                        choices: choices.into_iter().map(|(_, _, _, v)| v).collect(),
                                    }),
                                });
                                return Ok(Outcome::Yielded);
                            }
                            None => {
                                if default.tag == 0x00 {
                                    if mask & 0x80 == 0 {
                                        return Err("bad client".into());
                                    }
                                    stack.push(Val::null());
                                } else {
                                    stack.push(default);
                                }
                            }
                        }
                    }
                }
                // PromptCheck: `empty prompt list` when an empty in-list sentinel
                // is on top. Otherwise the input answer stays on the stack.
                0x0ba => {
                    if stack.last().is_some_and(|v| v.tag == 0x22) {
                        return Err("empty prompt list".into());
                    }
                }
                // params2list(text); stack is text. Parses `?a=1&b=2;c` style
                // params into a runtime list of keys with assoc values.
                0xb8 => {
                    let text = stack.pop().unwrap_or(Val::null());
                    let s = if text.tag == 0x06 { self.string_of(text.data) } else { String::new() };
                    stack.push(self.params2list(&s));
                }
                // flick(icon, object). The compiler pushes the icon/state first
                // and the target second (confirmed by `button/Click`), so the
                // operand stack is bottom→top [icon, object]. Flick returns no
                // value; its wire frames are queued for the net loop.
                0x5c => {
                    let object = stack.pop().unwrap_or_else(Val::null);
                    let icon = stack.pop().unwrap_or_else(Val::null);
                    if let Some((object, kind)) = self.flick_target(object) {
                        use crate::net::messages::FlickIcon;
                        let effect = match self.appearance_icon(icon) {
                            Val { tag: 0x0c, data } => Some(FlickIcon::Resource(data)),
                            Val { tag: 0x06, .. } => Some(FlickIcon::State(self.wire_text(icon))),
                            Val { tag: 0x00, .. } => None,
                            _ => {
                                self.diagnose(f, "unsupported flick appearance".into());
                                None
                            }
                        };
                        if let Some(effect) = effect {
                            self.outbound.borrow_mut().push(Outbound::Flick {
                                clients: Vec::new(), object, kind, effect,
                            });
                        }
                    }
                }
                // NOP.
                0x9c => {}
                // ToNull: the top value becomes null.
                0xbd => {
                    if let Some(top) = stack.last_mut() {
                        *top = Val::null();
                    }
                }
                // NotFlag.
                0x4f => f.flag = !f.flag,
                // NewListTarget builds dd.exe's shared scratch list from the stack; a
                // fresh list is the same to DM code.
                0x58 => {
                    let argc = *words.get(pc).ok_or("missing list argument count")? as usize;
                    pc += 1;
                    let start = stack.len().checked_sub(argc).ok_or("missing list arguments")?;
                    let items = stack.split_off(start);
                    let id = f.push_list(items);
                    stack.push(Val { tag: 0x28, data: id });
                }
                // Legacy `target << sound(file, repeat)` at volume 100 (no 516 compiler
                // path emits it).
                0x06 => {
                    let repeat = stack.pop().unwrap_or_else(Val::null);
                    let file = stack.pop().unwrap_or_else(Val::null);
                    let target = stack.pop().unwrap_or_else(Val::null);
                    let repeat = self.truthy(&repeat);
                    self.send_legacy_sound(target, file, repeat, false, 0.0, 100.0);
                }
                // Legacy `target << sound(file, repeat, wait, channel, volume)`.
                0xd5 => {
                    let argc = *words.get(pc).ok_or("missing sound argument count")? as usize;
                    pc += 1;
                    let start = stack.len().checked_sub(argc).ok_or("missing sound arguments")?;
                    let args = stack.split_off(start);
                    let target = stack.pop().unwrap_or_else(Val::null);
                    let arg = |i: usize| args.get(i).copied().unwrap_or_else(Val::null);
                    let volume = if args.len() > 4 { arg(4).as_f32() } else { 100.0 };
                    self.send_legacy_sound(target, arg(0), self.truthy(&arg(1)), self.truthy(&arg(2)), arg(3).as_f32(), volume);
                }
                // Legacy `target << /sound`.
                0xd6 => {
                    let sound = stack.pop().unwrap_or_else(Val::null);
                    let target = stack.pop().unwrap_or_else(Val::null);
                    if self.is_sound_datum(sound)
                        && let Some(fields) = self.sound_fields(sound)
                        && let Some(clients) = self.wire_targets(&target)
                    {
                        self.outbound.borrow_mut().push(Outbound::Sound { clients, sound: fields });
                    }
                }
                // BadInstruction: dd.exe reports it and carries on.
                0xd8 => eprintln!("BYOND Error: bad instruction: {op}"),
                // `.(arglist(L))`: this proc again, with L as its arguments.
                0xca => {
                    let list = stack.pop().unwrap_or_else(Val::null);
                    let pid = self.exec.cur_proc.get();
                    let argv = self.bind_arglist(pid, list, f)?;
                    let r = self.call_frame(pid, argv, depth + 1, f.src, f)?;
                    if self.exec.suspended.get() {
                        self.suspend_frame(words, pc, stack, f, ResumeAction::Push, *del_epoch);
                        return Ok(Outcome::Yielded);
                    }
                    stack.push(r);
                }
                // `call_ext(lib, func)(arglist(L))`.
                0x117 => {
                    let list = stack.pop().unwrap_or_else(Val::null);
                    let function = stack.pop().unwrap_or_else(Val::null);
                    let library = stack.pop().unwrap_or_else(Val::null);
                    let args = if list.tag == 0x28 { f.list_items(list.data) } else { Vec::new() };
                    match self.call_ext(f, depth, library, function, &args)? {
                        super::byondapi::ApiCall::Value(v) => stack.push(v),
                        super::byondapi::ApiCall::Wait(h) => {
                            crate::engine::park::park(self, words, pc, stack, f, h);
                            return Ok(Outcome::Yielded);
                        }
                        super::byondapi::ApiCall::Await(id) => {
                            self.byondapi_park(words, pc, stack, f, id);
                            return Ok(Outcome::Yielded);
                        }
                    }
                }
                // `load_ext(lib, func)`: resolve and cache an external function handle.
                0x17f => {
                    let argc = *words.get(pc).unwrap_or(&0) as usize;
                    pc += 1;
                    let args = pop_arguments(stack, argc);
                    stack.push(self.make_pixloc(f, &args)?);
                }
                0x179 => {
                    let function = stack.pop().unwrap_or_else(Val::null);
                    let library = stack.pop().unwrap_or_else(Val::null);
                    let lib = self.render_val(&library);
                    let func = self.render_val(&function);
                    let symbol = super::byondapi::parse_function(&func).map_or(func.as_str(), |(name, _)| name);
                    if !super::native::shimmed_library(&lib) {
                        if let Err(err) = super::native::resolve(&self.base_dir, &lib, symbol) {
                            super::native::warn_once(&lib, &func, &err);
                            return Err(super::native::missing_procedure_error());
                        }
                    }
                    let mut table = f.world.loaded_ext.borrow_mut();
                    let idx = table.iter().position(|(l, fn_name)| l == &lib && fn_name == &func).unwrap_or_else(|| {
                        let i = table.len();
                        table.push((lib, func));
                        i
                    });
                    stack.push(Val { tag: EXT_FN_TAG, data: idx as u32 });
                }
                // `call_ext(loaded)(args...)` and `call_ext(loaded)(arglist(L))`.
                0x17a | 0x17b => {
                    let args = if op == 0x17a {
                        let argc = *words.get(pc).unwrap_or(&0) as usize;
                        pc += 1;
                        let start = stack.len().checked_sub(argc).ok_or("missing external call arguments")?;
                        stack.split_off(start)
                    } else {
                        let list = stack.pop().unwrap_or_else(Val::null);
                        if list.tag == 0x28 { f.list_items(list.data) } else { Vec::new() }
                    };
                    let handle = stack.pop().unwrap_or_else(Val::null);
                    let pair = (handle.tag == EXT_FN_TAG)
                        .then(|| f.world.loaded_ext.borrow().get(handle.data as usize).cloned())
                        .flatten();
                    let Some((lib, func)) = pair else {
                        return Err(format!("{} is not an external function", self.describe_arg(f, handle)));
                    };
                    let library = Val { tag: 0x06, data: self.alloc_string(lib) };
                    let function = Val { tag: 0x06, data: self.alloc_string(func) };
                    match self.call_ext(f, depth, library, function, &args)? {
                        super::byondapi::ApiCall::Value(v) => stack.push(v),
                        super::byondapi::ApiCall::Wait(h) => {
                            crate::engine::park::park(self, words, pc, stack, f, h);
                            return Ok(Outcome::Yielded);
                        }
                        super::byondapi::ApiCall::Await(id) => {
                            self.byondapi_park(words, pc, stack, f, id);
                            return Ok(Outcome::Yielded);
                        }
                    }
                }
                // `A := B`: A's operator:=(B) when A is a datum that has one, keeping A
                // (or the non-null result); otherwise a plain assignment.
                0x15a => {
                    let var = self.assignment_target(f, decode_var(words, &mut pc))?;
                    let b = stack.pop().unwrap_or_else(Val::null);
                    let cur = get_var(f, &var);
                    match self.call_operator(f, cur, ":=", b, depth)? {
                        Some(r) => {
                            if r.tag != 0x00 && r != cur {
                                self.assign(f, var, r, depth)?;
                            }
                        }
                        None => self.assign(f, var, b, depth)?,
                    }
                }
                // `a <=> b`: operator<=> on a datum, else -1, 0 or 1 for numbers (null
                // is 0) and for texts.
                0x17d => {
                    let b = stack.pop().unwrap_or_else(Val::null);
                    let a = stack.pop().unwrap_or_else(Val::null);
                    if let Some(r) = self.call_operator(f, a, "<=>", b, depth)? {
                        stack.push(r);
                        continue;
                    }
                    let order = match (a.tag, b.tag) {
                        (0x2A | 0x00, 0x2A | 0x00) => a.as_f32().partial_cmp(&b.as_f32()),
                        (0x06, 0x06) => Some(self.string_of(a.data).cmp(&self.string_of(b.data))),
                        _ => None,
                    };
                    let Some(order) = order else {
                        return Err(self.compare_error(f, a, b));
                    };
                    stack.push(Val::num(match order {
                        std::cmp::Ordering::Less => -1.0,
                        std::cmp::Ordering::Equal => 0.0,
                        std::cmp::Ordering::Greater => 1.0,
                    }));
                }
                // shutdown(): DD's ShutdownWorld, deferred; the proc carries on.
                0x5d => self.request_shutdown(),
                // shutdown(addr, natural): a null address is this world.
                0xb6 => {
                    let _natural = stack.pop().unwrap_or_else(Val::null);
                    let addr = stack.pop().unwrap_or_else(Val::null);
                    if addr.tag == 0x00 {
                        self.request_shutdown();
                    } else {
                        self.diagnose(f, "shutdown() of a child world: startup() worlds are not supported".to_owned());
                    }
                    stack.push(Val::null());
                }
                _ => return Err(format!("unimplemented opcode 0x{op:x} at word {here}")),
            }
        }
        if self.exec.hard_delete_epoch.get() != *del_epoch
            && self.scrub_frame_after_hard_delete(f, stack, del_epoch)
        {
            return Ok(Outcome::Done(Val::null()));
        }
        Ok(Outcome::Done(f.dot))
    }

    fn exec_list_set(
        &self,
        f: &mut Frame,
        stack: &[Val],
        lst: Val,
        idx: Val,
        value: Val,
        depth: usize,
    ) -> Result<(), String> {
        if lst.tag == 0x28 && f.world.vars_proxies.borrow().get(&lst.data).copied() == Some(VarProxy::Global) {
            self.global_index_write(f, idx, value)?;
            return Ok(());
        }
        if lst.tag == 0x29 {
            let called = {
                let _val_root = super::refcount::CountedRoots::enter_one(
                    &self.exec, &self.world.ref_counts, value,
                );
                self.call_operator_args(f, lst, "[]=", &[idx, value], depth)?
            };
            if called.is_some() {
                self.settle_zero_queue_in_frame(f, stack);
                return Ok(());
            }
        }
        if lst == WORLD_CONTENTS || is_typepath_list_default(lst) || self.vis_view(lst).is_some()
            || (lst.tag == 0x28 && f.world.contents.borrow().atom_of_view(lst.data).is_some())
        {
            return Err("cannot write to indexed value in this type of list".into());
        }
        if lst.tag == 0x06 {
            return Err(text_index_write_error(idx).into());
        }
        self.overlay_index_write(lst)?;
        list_index_in_bounds(f, lst, idx)?;
        // Only a filter value can introduce a previously unseen attached
        // list. Every other write asks the ownership cache, so ordinary
        // list writes never scan the whole object table.
        let owner = if value.tag == 0x29 && self.is_filter(value) {
            self.filter_list_owner(f, lst)
        } else {
            self.known_filter_list_owner(lst)
        };
        if let Some(owner) = owner
            && self.filter_list_index_set(f, owner, lst, idx, value)?
        {
            return Ok(());
        }
        if lst.tag == 0x28 {
            let proxy_opt = f.world.vars_proxies.borrow().get(&lst.data).copied();
            if let Some(proxy) = proxy_opt {
                if idx.tag == 0x06 {
                    self.vars_write_field(f, proxy, idx.data, value, depth)?;
                } else if idx.tag == 0x2a {
                    return Err("cannot write to indexed value in this type of list".into());
                } else {
                    return Err("bad index".into());
                }
            } else {
                f.lists().index_set(lst.data, idx, value);
            }
        } else if lst.tag == 0x29
            && self.builtin_types.borrow().get(&lst.data)
                .is_some_and(|t| t.path == "/savefile")
        {
            // `F["key"] = v` compiles to ListSet, so the savefile write
            // belongs here alongside ListGet's read.
            let key = self.render_val(&idx);
            self.savefile_write(f, lst.data, &key, value, depth)?;
        } else if lst.tag == 0 || (lst.tag == 0x29 && !f.heap().exists(lst.data)) {
            return Err(if idx.tag == 0x2a {
                "cannot write to indexed value in this type of list"
            } else {
                "bad index"
            }
            .into());
        }
        Ok(())
    }

    /// Resolve a type-path value to its class id. Tag 0x3B with data 0 is the
    /// built-in `/client` path and has no encoded class id.
    fn type_class_id(&self, value: Val) -> Option<usize> {
        match value.tag {
            0x3b if value.data == 0 => self.class_paths.iter().position(|p| p == "/client"),
            0x08..=0x0b | 0x20 | 0x3f => Some(value.data as usize),
            _ => None,
        }
    }

    /// Takes the savefile slot an `Index` left at stack position `pos` of frame `f`
    /// (`F["k"] << x` and `F["k"] >> v` compile `F["k"]` as `Index`). A slot left
    /// anywhere else is stale and dropped, so a plain `F["k"]` read or an unrelated
    /// `<<` never writes into the savefile.
    fn take_savefile_slot(&self, f: &Frame, pos: usize) -> Option<(u32, String)> {
        let slot = self.exec.last_savefile_slot.borrow_mut().take()?;
        (slot.2 == f as *const Frame as usize && slot.3 == pos).then_some((slot.0, slot.1))
    }

    /// `container[index]` as `Index` (0xB0) reads it. A list answers by 1-based
    /// position; anything else is null. On a savefile, `Index` only names the
    /// buffer the following `<<` or `>>` uses (`take_savefile_slot`).
    fn index_value(&self, f: &Frame, container: Val, index: Val) -> Val {
        if container.tag == 0x28 {
            let position = index.as_f32();
            if position >= 1.0 && position.fract() == 0.0 {
                let items = f.list_items(container.data);
                if let Some(value) = items.get(position as usize - 1) {
                    return *value;
                }
            }
        }
        Val::null()
    }

    // Newly constructed empty icons use pixel-store handles; sourced icons can
    // live on the object heap. Both have the same DM class for type checks.
    fn typecheck_class(&self, f: &Frame, value: Val) -> Option<u32> {
        match value.tag {
            PIXELS => self.class_by_path("/icon").map(|id| id as u32),
            0x29 => f.heap().allocated_class(value.data),
            _ => None,
        }
    }

    pub(crate) fn is_object_type(&self, f: &Frame, value: Val, expected: Val) -> bool {
        if !matches!(value.tag, 0x29 | PIXELS) || !matches!(expected.tag, 0x08..=0x0b | 0x20 | 0x24 | 0x3b | 0x3F) {
            return false;
        }
        // A built-in path number (notably /savefile = 0) is not an index
        // into the DMB class table. Other built-in paths carry a string id.
        let builtin_path = (expected.tag == 0x24).then(|| {
            builtin_type_path(expected.data)
                .map(std::borrow::Cow::Borrowed)
                .unwrap_or_else(|| self.string_text(expected.data))
        });
        // A built-in datum (`/sound`, `/savefile`, ...) has no class id; its
        // identity is the type path recorded at construction.
        if value.tag == 0x29 && let Some(builtin) = self.builtin_types.borrow().get(&value.data) {
            if builtin.path == super::filters::FILTER_PATH {
                return false;
            }
            let wanted = builtin_path.as_deref().or_else(|| {
                self.class_paths.get(expected.data as usize).map(String::as_str)
            });
            return wanted.is_some_and(|w| builtin.path == w || w == "/datum"
                || builtin.path.strip_prefix(w).is_some_and(|suffix| suffix.starts_with('/')));
        }
        let Some(mut class) = self.typecheck_class(f, value) else { return false };
        // Tag 0x3B with data 0 is the built-in `/client` type path. It carries no
        // class id, unlike 0x08..=0x0B/0x20/0x3F type paths.
        if expected.tag == 0x3b && expected.data == 0 {
            return self.class_is_client(class);
        }
        let expected_class = if let Some(path) = builtin_path {
            let Some(index) = self.class_by_path(&path) else { return false };
            index as u32
        } else {
            expected.data
        };
        for _ in 0..64 {
            if class == expected_class {
                return true;
            }
            let Some(&parent) = self.world.class_parents.get(class as usize) else { break };
            class = parent;
        }
        false
    }

    /// True when the class is `/client` or derives from it.
    pub(crate) fn class_is_client(&self, class: u32) -> bool {
        class == super::state::BUILTIN_CLIENT_CLASS || self.world.dir_set.is_client_class(class)
    }

    /// Resolve a `flick()` target to its object id and wire atom kind. Stock
    /// uses kind 2 for objs, 3 for mobs, 1 for turfs and 4 for areas in the
    /// `0x00c7` target frame.
    fn flick_target(&self, target: Val) -> Option<(u32, u8)> {
        if target.tag != 0x29 {
            return None;
        }
        let class = self.heap().class_of(target.data)?;
        let path = self.class_paths.get(class as usize)?.as_str();
        let kind = match class_type_tag(path) {
            0x08 => 3, // mob
            0x09 => 2, // obj
            0x0A => 1, // turf
            0x0B => 4, // area
            _ => return None,
        };
        Some((target.data, kind))
    }

    /// The positional storage used by these opcodes excludes virtual contents and alist keys.
    /// An alist can still have positional entries written through the native list API.
    pub(super) fn positional_items(&self, list: Val) -> Vec<Val> {
        if list.tag != 0x28 {
            return Vec::new();
        }
        let contents = self.world.contents.borrow();
        if let Some((owner, kind)) = contents.atom_of_view(list.data)
            && kind != 0x0b
        {
            return contents.atom_items(owner).map(Val::object).collect();
        }
        drop(contents);
        self.lists().positional_items(list.data)
    }

    /// Resolve a DM output target to VM object ids of `/client` instances.
    /// `None` = nothing to send to; `Some(empty)` = broadcast (the `world` target).
    /// Mobs route through their `client` field, lists flatten, null drops.
    pub(crate) fn wire_targets(&self, target: &Val) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        let mut broadcast = false;
        let mut todo = vec![*target];
        let mut visited = 0usize;
        while let Some(v) = todo.pop() {
            visited += 1;
            if visited > 4096 {
                break;
            }
            match v.tag {
                0x0e => broadcast = true, // world
                0x28 => {
                    todo.extend(self.positional_items(v));
                }
                0x29 => {
                    let Some(class) = self.heap().class_of(v.data) else { continue };
                    if self.class_is_client(class) {
                        out.push(v.data);
                        continue;
                    }
                    if self.world.class_tags.get(class as usize) == Some(&0x08) {
                        let bound = self.heap().get(v.data, self.client_field).filter(|c| c.tag == 0x29);
                        if let Some(c) = bound {
                            let client_class = self.heap().class_of(c.data);
                            if client_class.is_some_and(|class| self.class_is_client(class)) {
                                out.push(c.data);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if broadcast {
            Some(Vec::new())
        } else if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    /// Resolve the `/client` a prompt must be shown on. `input()`/`alert()`
    /// normally name the acting mob, which routes through its `client` field;
    /// fall back through `usr` and `src` for calls that omit the recipient.
    /// `a ~= b`: identical values, matrices with equal components (a matrix also
    /// matches a list of its six numbers), and lists whose items and associated
    /// values match in order; items compare as `==`, so nested lists compare by
    /// reference (dd.exe, probe `worldfix`; OpenDream `Operators/equivalence.dm`).
    fn equivalent(&self, f: &Frame, a: Val, b: Val) -> bool {
        if val_eq(&a, &b) {
            return true;
        }
        let ma = self.matrix_components(f, a);
        let mb = self.matrix_components(f, b);
        let list_numbers = |v: Val| -> Option<Vec<f32>> {
            (v.tag == 0x28).then(|| f.list_keys(v.data)).and_then(|items| {
                items.iter().map(|x| (x.tag == 0x2A).then(|| x.as_f32())).collect()
            })
        };
        match (ma, mb) {
            (Some(x), Some(y)) => return x == y,
            (Some(m), None) => return list_numbers(b).is_some_and(|l| l == m),
            (None, Some(m)) => return list_numbers(a).is_some_and(|l| l == m),
            _ => {}
        }
        if a.tag != 0x28 || b.tag != 0x28 {
            return false;
        }
        let (ia, ib) = (f.list_keys(a.data), f.list_keys(b.data));
        if ia.len() != ib.len() {
            return false;
        }
        let lists = f.lists();
        ia.iter().zip(&ib).all(|(x, y)| {
            if !val_eq(x, y) {
                return false;
            }
            if x.tag == 0x2A {
                return true;
            }
            let va = lists.get(a.data, *x).unwrap_or_else(Val::null);
            let vb = lists.get(b.data, *y).unwrap_or_else(Val::null);
            val_eq(&va, &vb)
        })
    }

    /// The client an alert()/input() goes to: the given target, else usr (DM
    /// reference: `Usr=usr`). `src` is never a fallback.
    fn prompt_client(&self, target: &Val, f: &Frame) -> Option<u32> {
        for candidate in [*target, f.usr] {
            if let Some(ids) = self.wire_targets(&candidate) {
                if let Some(id) = ids.into_iter().next() {
                    return Some(id);
                }
            }
        }
        None
    }

    /// A list member as a c2s DMValue `(kind, value)` payload. The pair only
    /// has to round-trip through s2c `0x0039` and back for indexed answers;
    /// the original Val is kept by the parked task and restored by index.
    fn input_choice_wire(&self, v: &Val) -> (u8, u32) {
        match v.tag {
            0x00 => (0x00, 0x0000_ffff),
            0x06 => (0x06, v.data),
            0x2a => (0x01, v.data),
            0x29 => {
                let class = self.heap().class_of(v.data);
                let path = class.and_then(|c| self.class_paths.get(c as usize)).map_or("", String::as_str);
                match class_type_tag(path) {
                    0x08 => (0x02, v.data), // mob
                    0x09 => (0x01, v.data), // obj/datum
                    0x0a => (0x07, v.data), // turf by id
                    0x0b => (0x04, v.data), // area
                    _ => (0x01, v.data),
                }
            }
            _ => (0x01, v.data),
        }
    }

    /// The choice text stock DreamSeeker lists in `0x003f` and echoes, escaped,
    /// in `0x0063`. For Reboot World these are plain strings such as
    /// `Regular Restart`.
    fn prompt_choice_text(&self, v: &Val) -> String {
        self.wire_text(*v)
    }

    /// Render a value as a wire text argument (control id, prop list, cache name):
    /// null becomes empty, everything else renders as DM would.
    /// `bounds()`/`obounds()`: the turfs, objs and mobs whose pixel boxes overlap a
    /// box (touching edges don't count). Forms: `(Ref, Dist)` grows Ref's box by
    /// Dist pixels on every side; `(Ref, x_off, y_off, extra_w, extra_h)` shifts and
    /// resizes it; `(x, y, width, height, z)` is absolute, with x=1,y=1 the map's
    /// lower-left pixel. obounds leaves Ref out. Results run turf by turf (rows
    /// from the bottom), each turf followed by its overlapping contents
    /// (tests/probes_diff/boundsprobe).
    fn bounds_items(&self, f: &Frame, args: &[Val], outer: bool) -> Result<Vec<Val>, String> {
        let num = |i: usize| args.get(i).map_or(0, |v| v.as_f32() as i32);
        let first = args.first().copied().unwrap_or_else(Val::null);
        let (query, z, skip) = if first.tag == 0x29 {
            let (mut b, z) = self.pixel_box(f, first).ok_or("invalid bounds")?;
            if args.len() >= 3 {
                b.x0 += num(1);
                b.y0 += num(2);
                b.x1 += num(1) + num(3);
                b.y1 += num(2) + num(4);
            } else {
                let dist = num(1);
                b = PixelBox { x0: b.x0 - dist, y0: b.y0 - dist, x1: b.x1 + dist, y1: b.y1 + dist };
            }
            (b, z, outer.then_some(first.data))
        } else if args.len() >= 5 && args[..4].iter().all(|v| v.tag == 0x2a) {
            let (x0, y0) = (num(0) - 1, num(1) - 1);
            (PixelBox { x0, y0, x1: x0 + num(2), y1: y0 + num(3) }, num(4), None)
        } else {
            return Err("invalid bounds".into());
        };
        let (sx, sy) = self.tile_pixels(f);
        // Movables can hang a tile past their own turf through step and bound
        // offsets, so look one tile wider than the box for them.
        let (tx0, tx1) = (query.x0.div_euclid(sx), (query.x1 - 1).div_euclid(sx) + 2);
        let (ty0, ty1) = (query.y0.div_euclid(sy), (query.y1 - 1).div_euclid(sy) + 2);
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let Some(turf) = self.turf_at(tx, ty, z) else { continue };
                let turf_box = PixelBox { x0: (tx - 1) * sx, y0: (ty - 1) * sy, x1: tx * sx, y1: ty * sy };
                if turf_box.overlaps(&query) && Some(turf) != skip {
                    out.push(Val::object(turf));
                }
                let members: Vec<u32> = f.world.contents.borrow().atom_items(turf).collect();
                for item in members {
                    if Some(item) == skip || !matches!(object_tag(f, item), 0x08 | 0x09) {
                        continue;
                    }
                    if self.pixel_box(f, Val::object(item)).is_some_and(|(b, _)| b.overlaps(&query))
                        && seen.insert(item)
                    {
                        out.push(Val::object(item));
                    }
                }
            }
        }
        Ok(out)
    }

    /// An atom's bounding box in map pixels and its z: a turf's tile, or a movable's
    /// `bound_*` box offset by `step_x`/`step_y` from the turf it stands on. Movables
    /// off the map or inside another object have none.
    pub(crate) fn pixel_box(&self, f: &Frame, atom: Val) -> Option<(PixelBox, i32)> {
        if atom.tag != 0x29 {
            return None;
        }
        let kind = object_tag(f, atom.data);
        let turf = match kind {
            0x0A => atom.data,
            0x08 | 0x09 => {
                let loc = object_loc(f, atom.data)?;
                (object_tag(f, loc) == 0x0A).then_some(loc)?
            }
            _ => return None,
        };
        let (x, y, z) = f.world.grid.borrow().positions.get(&turf).copied()?;
        let (sx, sy) = self.tile_pixels(f);
        let (x0, y0) = ((x - 1) * sx, (y - 1) * sy);
        if kind == 0x0A {
            return Some((PixelBox { x0, y0, x1: x0 + sx, y1: y0 + sy }, z));
        }
        let var = |name: &str, default: i32| {
            self.field_by_name(atom, name).filter(|v| v.tag == 0x2a).map_or(default, |v| v.as_f32() as i32)
        };
        // bound_width/bound_height default to world.icon_size (dd.exe, probe
        // `boundsicon`); the class table holds the built-in 32, so an unset 32 is
        // read as the tile size.
        let size_var = |name: &str, tile: i32| {
            let value = var(name, tile);
            let id = self.alloc_name(name);
            let explicit = f.heap().own(atom.data, id).is_some();
            if value == PIXELS_PER_TILE && !explicit { tile } else { value }
        };
        let left = x0 + var("step_x", 0) + var("bound_x", 0);
        let bottom = y0 + var("step_y", 0) + var("bound_y", 0);
        Some((
            PixelBox {
                x0: left,
                y0: bottom,
                x1: left + size_var("bound_width", sx),
                y1: bottom + size_var("bound_height", sy),
            },
            z,
        ))
    }

    /// Map pixels per tile, x and y: world.icon_size from the DMB (dd.exe, probe
    /// `boundsicon`).
    fn tile_pixels(&self, f: &Frame) -> (i32, i32) {
        let (w, h) = (i32::from(f.world.tile_w), i32::from(f.world.tile_h));
        if w > 0 && h > 0 { (w, h) } else { (PIXELS_PER_TILE, PIXELS_PER_TILE) }
    }

    /// `bounds_dist(Ref, Target)`: pixels the boxes would have to close to touch;
    /// negative when they overlap (two objects on one turf are -32). It is the larger
    /// of the x and y gaps, so diagonal neighbours one tile apart are 32.
    fn bounds_distance(&self, f: &Frame, a: Val, b: Val) -> Result<f32, String> {
        let ((ba, za), (bb, zb)) = (
            self.pixel_box(f, a).ok_or("invalid bounds")?,
            self.pixel_box(f, b).ok_or("invalid bounds")?,
        );
        if za != zb {
            return Ok(f32::INFINITY);
        }
        let gap_x = (bb.x0 - ba.x1).max(ba.x0 - bb.x1);
        let gap_y = (bb.y0 - ba.y1).max(ba.y0 - bb.y1);
        Ok(gap_x.max(gap_y) as f32)
    }

    fn wire_text(&self, v: Val) -> String {
        match v.tag {
            0x00 => String::new(),
            _ => self.render_val(&v),
        }
    }

    fn queue_control_file(&self, clients: Vec<u32>, file: Val, action: &str, field: &str, option: Val) {
        let mut params = format!("##action={action}");
        if option.tag != 0 {
            params.push_str(&format!(";{field}={}", super::text::params_escape(&self.wire_text(option))));
        }
        self.queue_file_send(clients, file, None, params);
    }

    /// `target << output(msg, control)`.
    ///
    /// - A null `msg` with a control empties that control: stock sends `0x00b4`
    ///   with the control's name and no `0x00a7`.
    /// - A file with no control is the statement `target << file`.
    /// - A file with a control is shown there as its contents, like `browse`.
    pub(super) fn queue_output(&self, target: Val, msg: Val, control: Val) {
        use super::super::net::messages::{window_clear, S2C_WINDOW_CLEAR};
        let Some(clients) = self.wire_targets(&target) else { return };
        if matches!(msg.tag, 0x0c | 0x27) {
            if control.tag == 0 {
                self.output_file(target, msg);
            } else {
                self.queue_control_file(clients, msg, "output_file", "window", control);
            }
            return;
        }
        let control = self.wire_text(control);
        let action = if msg.tag == 0x00 && !control.is_empty() {
            Outbound::Frame { clients, typ: S2C_WINDOW_CLEAR, body: window_clear(&control) }
        } else {
            Outbound::WinOutput { clients, text: self.wire_text(msg), control }
        };
        self.outbound.borrow_mut().push(action);
    }

    /// True when this value is a built-in `/sound` datum.
    fn is_sound_datum(&self, v: Val) -> bool {
        if v.tag != 0x29 {
            return false;
        }
        self.builtin_types
            .borrow()
            .get(&v.data)
            .is_some_and(|t| t.path == "/sound")
    }

    /// Read a `/sound` datum's vars into DD's stored sound form, the way DD's
    /// `target << sound` does: numbers convert as `Value2Num` (non-numbers are
    /// 0), pan/volume/status become bytes, `environment`/`echo`/`transform`
    /// lists fill fixed float blocks, and `offset`/`pitch`/`params`/`atom`
    /// set their flag only when given. A non-resource file slot sends no file;
    /// /sound/New, rather than output, caches scalar text/file arguments.
    pub(super) fn sound_fields(&self, v: Val) -> Option<super::super::net::messages::SoundFields> {
        use super::super::net::messages::*;
        let var = |name: &str| self.field_by_name(v, name).unwrap_or(Val::null());
        let num = |name: &str| -> f32 {
            let x = var(name);
            if x.tag == 0x2a { x.as_f32() } else { 0.0 }
        };
        let to_s1 = |n: f32| (n as i32) as i8;
        let mut s = SoundFields::plain(SOUND_NO_FILE);
        // `file`: a resource, or a list whose first three entries are the main
        // file and two alternates. A null file stays the null ref.
        let file = var("file");
        let as_ref = |x: Val| -> u32 {
            if x.tag == 0x0c { x.data } else { SOUND_NO_FILE }
        };
        if file.tag == 0x28 {
            let items = self.lists().items(file.data);
            let mut refs = [SOUND_NO_FILE; 3];
            for (slot, item) in items.iter().take(3).enumerate() {
                refs[slot] = as_ref(*item);
            }
            s.resource_id = refs[0];
            s.extra_files = [refs[1], refs[2]];
        } else {
            s.resource_id = as_ref(file);
        }
        let repeat = to_s1(num("repeat"));
        s.repeat = if repeat as i32 > 2 { 1 } else { repeat as u8 };
        s.wait = self.truthy(&var("wait")) as u8;
        s.channel = num("channel") as i32 as i16;
        s.frequency = num("frequency");
        s.pan = sound_pan_byte(num("pan"));
        s.volume = sound_volume_byte(num("volume"));
        s.priority = to_s1(num("priority")) as u8;
        s.status = ((num("status") as f64 + 0.5) as i32).clamp(0, 0xff) as u8;
        let env = var("environment");
        s.environment = match env.tag {
            0x28 => {
                let items = self.lists().items(env.data);
                if items.is_empty() {
                    -2
                } else {
                    let mut block = SOUND_ENV_DEFAULT;
                    for (i, item) in items.iter().take(23).enumerate() {
                        if item.tag != 0x00 {
                            let x = if item.tag == 0x2a { item.as_f32() } else { 0.0 };
                            block[i] = if x < SOUND_ENV_MIN[i] {
                                SOUND_ENV_MIN[i]
                            } else if x > SOUND_ENV_MAX[i] {
                                SOUND_ENV_MAX[i]
                            } else {
                                x
                            };
                        }
                    }
                    s.env_params = Some(block);
                    -1
                }
            }
            0x2a => to_s1(env.as_f32()),
            _ => -1,
        };
        s.x = num("x");
        s.y = num("y");
        s.z = num("z");
        s.falloff = num("falloff");
        let echo = var("echo");
        if echo.tag == 0x28 {
            let mut block = SOUND_ECHO_DEFAULT;
            for (i, item) in self.lists().items(echo.data).iter().take(18).enumerate() {
                if item.tag != 0x00 {
                    let x = if item.tag == 0x2a { item.as_f32() } else { 0.0 };
                    block[i] = if x < SOUND_ECHO_MIN[i] {
                        SOUND_ECHO_MIN[i]
                    } else if x > SOUND_ECHO_MAX[i] {
                        SOUND_ECHO_MAX[i]
                    } else {
                        x
                    };
                }
            }
            s.echo = Some(block);
        }
        let offset = var("offset");
        s.offset = (offset.tag == 0x2a).then(|| offset.as_f32());
        let pitch = var("pitch");
        s.pitch = (pitch.tag == 0x2a && pitch.as_f32() != 0.0).then(|| pitch.as_f32());
        let params = var("params");
        s.params = match params.tag {
            0x06 => Some(self.string_of(params.data)),
            0x28 => Some(self.sound_params(params)),
            _ => None,
        };
        s.atom = self.flick_target(var("atom"));
        let transform = var("transform");
        if transform.tag == 0x28 {
            let mut m = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
            for (i, item) in self.lists().items(transform.data).iter().take(9).enumerate() {
                m[i] = if item.tag == 0x2a { item.as_f32() } else { 0.0 };
            }
            s.transform = Some(m);
        }
        Some(s)
    }

    /// The one connected client a `player` argument names: a `/client`, or a
    /// mob whose client is connected. World, lists and client-less mobs name
    /// none (DD's "bad client").
    fn player_client(&self, player: &Val) -> Option<u32> {
        if player.tag != 0x29 {
            return None;
        }
        match self.wire_targets(player) {
            Some(clients) if clients.len() == 1 => Some(clients[0]),
            _ => None,
        }
    }

    /// `target << file` for a cached resource: a music or sound file (DD type
    /// 1 or 2 by the cache entry's name) plays with DD's plain Sound state;
    /// any other file is pushed with `##action=output_file`.
    fn output_file(&self, target: Val, file: Val) {
        use super::super::net::messages::{file_name_type, SoundFields};
        let name = match file.tag {
            0x0c => self.icon_store.resource_name(file.data).unwrap_or_default(),
            _ => self.render_val(&file),
        };
        let Some(clients) = self.wire_targets(&target) else { return };
        if file.tag == 0x0c && matches!(file_name_type(&name), 1 | 2) {
            self.outbound.borrow_mut().push(Outbound::Sound { clients, sound: SoundFields::plain(file.data) });
            return;
        }
        self.queue_file_send(clients, file, None, "##action=output_file".to_owned());
    }

    /// `ftp(file, name)` (mode 0), `run(file)` (mode 1) and `<< file`
    /// (output_file): DD's FileSender push. The display name is the file
    /// part of `name` when given, else of the file's own name; the type byte
    /// is the cache entry's (here: by that name's extension).
    pub(super) fn queue_file_send(&self, clients: Vec<u32>, file: Val, name: Option<String>, params: String) -> bool {
        use super::super::net::messages::{file_name_type, file_push_blocked};
        use super::super::net::resource::res_id;
        let own = match file.tag {
            0x0c => self.icon_store.resource_name(file.data).unwrap_or_default(),
            0x06 | 0x27 => self.string_of(file.data),
            _ => String::new(),
        };
        let base = |p: &str| p.rsplit(['/', '\\']).next().unwrap_or(p).to_string();
        let display = name.filter(|n| !n.is_empty()).map(|n| base(&n)).unwrap_or_else(|| base(&own));
        if file_push_blocked(&display) || file_push_blocked(&own) {
            return false;
        }
        let Some(data) = self.file_bytes(file).map(|b| b.to_vec()) else {
            eprintln!("[file] {} is not readable; nothing sent", self.render_val(&file));
            return false;
        };
        let file_type = file_name_type(&own);
        self.outbound.borrow_mut().push(Outbound::FileSend {
            clients,
            completion: None,
            res_id: res_id(&data),
            file_type,
            name: display,
            params,
            data,
        });
        true
    }

    fn queue_winset(&self, player: Val, control: Val, params: impl FnOnce() -> String) {
        if let Some(clients) = self.wire_targets(&player) {
            self.outbound.borrow_mut().push(Outbound::WinSet { clients, control: self.wire_text(control), params: params() });
        }
    }

    pub(super) fn winset_text(&self, f: &Frame, value: Val) -> Result<String, String> {
        if value.tag == 0x28 {
            return self.list_to_params(f, value).map(|s| self.string_of(s.data));
        }
        Ok(self.wire_text(value))
    }

    /// Sound parameters use unescaped key/value strings.
    fn sound_params(&self, v: Val) -> String {
        match v.tag {
            0x00 => String::new(),
            0x28 => {
                let lists = self.lists();
                let escape = |value: &Val| self.render_val(value);
                let mut parts = Vec::new();
                for item in lists.items(v.data) {
                    let mut part = escape(&item);
                    if part.is_empty() {
                        continue;
                    }
                    if let Some(value) = lists.get(v.data, item).filter(|value| value.tag != 0x00) {
                        part.push('=');
                        part.push_str(&escape(&value));
                    }
                    parts.push(part);
                }
                parts.join(";")
            }
            _ => self.render_val(&v),
        }
    }

    pub(super) fn queue_browse(&self, target: Val, body: Val, options: Val) {
        if let Some(clients) = self.wire_targets(&target) {
            if matches!(body.tag, 0x0c | 0x27) {
                self.queue_control_file(clients, body, "browse_file", "options", options);
                return;
            }
            self.outbound.borrow_mut().push(Outbound::Browse {
                clients,
                body: self.wire_text(body),
                options: self.wire_text(options),
                close: body.tag == 0x00,
            });
        }
    }

    /// `params2list` (0xb8): splits params text on `&` and `;`, skips a leading
    /// `?`, keys become list items and `key=value` pairs become assoc entries. A key
    /// without `=` gets "". A repeated key appears once, and its value is the list of
    /// every value in order (dd.exe).
    /// Also used to build `href_list` for c2s topics, so it does not need a frame.
    pub(crate) fn params2list(&self, text: &str) -> Val {
        let mut keys: Vec<(String, Vec<String>)> = Vec::new();
        let body = text.strip_prefix('?').unwrap_or(text);
        for part in body.split(['&', ';']) {
            if part.is_empty() {
                continue;
            }
            let (raw_key, raw_value) = part.split_once('=').unwrap_or((part, ""));
            let (key, value) = (params_decode(raw_key), params_decode(raw_value));
            match keys.iter_mut().find(|(k, _)| *k == key) {
                Some((_, values)) => values.push(value),
                None => keys.push((key, vec![value])),
            }
        }
        let lists = self.lists();
        let text = |t: String| Val { tag: 0x06, data: self.alloc_string(t) };
        let id = lists.create(Vec::new(), false);
        for (key, mut values) in keys {
            let value = if values.len() == 1 {
                text(values.pop().unwrap_or_default())
            } else {
                let items = values.into_iter().map(text).collect();
                Val { tag: 0x28, data: lists.create(items, false) }
            };
            lists.set(id, text(key), value);
        }
        Val { tag: 0x28, data: id }
    }

    /// istype(v, Type) where Type is an object instance (its class: TG's
    /// isappearance() passes its magic /image instance) or an appearance (matches
    /// /image values in dd.exe). None for any other Type.
    pub(crate) fn istype_instance_or_appearance(&self, f: &Frame, v: Val, ty: Val) -> Option<bool> {
        let class = match ty.tag {
            0x29 | PIXELS => self.typecheck_class(f, ty),
            super::appearance::APPEARANCE => self.world.dir_set.image_class(),
            _ => return None,
        };
        let expected = class.map_or_else(Val::null, |class| Val { tag: 0x20, data: class });
        Some(self.is_object_type(f, v, expected))
    }

    /// locate(text): a BYOND text ref, a `[tag]` ref, or a bare tag (TG's
    /// `get_armor_by_type()` passes one unwrapped). `runtime/textref.rs`.
    fn locate_text(&self, f: &Frame, stack: &[Val], text: &str, container: Val) -> Val {
        let target = self.locate_text_ref(text, true).0;
        if target.tag == super::appearance::APPEARANCE {
            return if self.appearance_ref_is_live(f, stack, target) { target } else { Val::null() };
        }
        self.observe_appearance_lifetime(f, stack, target, container)
    }

    fn locate_type(&self, f: &Frame, stack: &[Val], kind: Val, container: Val) -> Val {
        // locate(ref or tag) in container: the value it names, only when it is in
        // the container (OpenDream `Builtins/LocateIn.dm`; dd.exe, probe `worldfix`).
        if kind.tag == 0x06 {
            let found = self.locate_text(f, stack, &self.string_of(kind.data), container);
            if found.tag == 0x00 {
                return Val::null();
            }
            // A text ref names a datum or a list. Both can appear in a plain
            // list (TG's VV list links use list refs); only datums can appear
            // in an atom's contents.
            let inside = match container {
                WORLD => true,
                Val { tag: 0x28, data } => f.list_items(data).iter().any(|item| val_eq(item, &found)),
                Val { tag: 0x29, data } if found.tag == 0x29 => {
                    let contents = f.world.contents.borrow();
                    if object_tag(f, data) == 0x0b {
                        contents.area_items(f, data).any(|id| id == found.data)
                    } else {
                        contents.get(data).contains(&found.data)
                    }
                }
                _ => false,
            };
            return if inside { found } else { Val::null() };
        }
        let heap = f.heap();
        let search_class = match kind.tag {
            0x08..=0x0b | 0x20 => Some(kind.data),
            0x29 if container != WORLD => heap.class_of(kind.data),
            _ => None,
        };
        let Some(search_class) = search_class else {
            let Val { tag: 0x28, data } = container else { return Val::null() };
            let entries = f.list_items(data);
            // Native lists match other lists of the same kind, independently of their contents.
            let alist_type = kind.tag == 0x59
                && self.class_paths.get(kind.data as usize).is_some_and(|path| path == "/alist");
            if kind.tag == 0x28 || alist_type {
                let alist = alist_type || f.lists().is_alist(kind.data);
                return entries.into_iter().find(|entry| {
                    entry.tag == 0x28 && f.lists().is_alist(entry.data) == alist
                }).unwrap_or_else(Val::null);
            }
            return entries.into_iter().find(|entry| val_eq(entry, &kind)).unwrap_or_else(Val::null);
        };
        let matches_type = |value: &Val| {
            // A list may contain a type path itself. Return that original list entry.
            let mut class = match value.tag {
                0x29 => heap.class_of(value.data).unwrap_or(DELETED_CLASS),
                0x08..=0x0b | 0x20 => value.data,
                _ => return false,
            };
            for _ in 0..64 {
                if class == search_class {
                    return true;
                }
                let Some(&parent) = self.world.class_parents.get(class as usize) else { break };
                class = parent;
            }
            false
        };
        let found = match container {
            WORLD => heap.ids()
                .filter(|&id| matches!(heap.kind_of(id), 0x08..=0x0b))
                .map(Val::object).find(matches_type),
            Val { tag: 0x28, data } => f.list_items(data).into_iter().find(matches_type),
            Val { tag: 0x29, data } => {
                let contents = f.world.contents.borrow();
                let is_area = heap.kind_of(data) == 0x0b;
                if is_area {
                    contents.area_items(f, data).map(Val::object).find(matches_type)
                } else {
                    contents.get(data).iter().copied().map(Val::object).find(matches_type)
                }
            }
            _ => None,
        };
        found.unwrap_or_else(Val::null)
    }

    pub(crate) fn named_arg_slot(&self, pid: usize, name: &str) -> Option<usize> {
        let params = self.lists.get(self.procs.get(pid)?.args)?;
        params.chunks_exact(4).position(|arg| {
            self.var_names.get(arg[2] as usize)
                .and_then(|&id| self.strings.get(id as usize))
                .is_some_and(|param| param == name)
        })
    }

    pub(super) fn bind_frame_args(&self, pid: usize, list: Val, f: &Frame) -> Result<CallArgs, String> {
        let lists = f.lists();
        if list.tag == 0x28 && lists.region_profile.is_none() && !lists.has_associations(list.data) && !lists.is_alist(list.data) {
            return Ok(lists.with_positions(list.data, CallArgs::from_slice));
        }
        self.bind_arglist(pid, list, f).map(CallArgs::from)
    }

    pub(crate) fn bind_arglist(&self, pid: usize, lst: Val, f: &Frame) -> Result<Vec<Val>, String> {
        let mut argv: Vec<Val> = Vec::new();
        if lst.tag == 0x28 {
            // Items that are text or number keys (have a value) are named arguments;
            // the rest are positional, in order: `arglist(list(1, "c"=3))` is `(1, c=3)`,
            // and `f(/obj = 2, 6)` passes /obj and 6 (dd.exe).
            let lists = f.lists();
            let assoc_items = lists.values_of(lst.data);
            argv = lists.items(lst.data).into_iter()
                .filter(|item| lists.is_alist(lst.data) || !matches!(item.tag, 0x06 | 0x2A) || lists.get(lst.data, *item).is_none())
                .collect();
            if lists.is_alist(lst.data) {
                argv.clear();
            }
            // Argument descriptors store four words per parameter.
            // The third word indexes the variable table.
            let params = self.procs.get(pid)
                .and_then(|proc| self.lists.get(proc.args));
            for (key, v) in assoc_items {
                let (tag, data) = (key.tag, key.data);
                let slot = match tag {
                    0x06 => {
                        let name = self.string_of(data);
                        let slot = self.named_arg_slot(pid, &name);
                        if slot.is_none() && params.is_some() {
                            return Err(format!("bad arg name '{name}'"));
                        }
                        slot
                    }
                    0x2A => {
                        let index = Val { tag, data }.as_f32();
                        if index >= 1.0 && index.fract() == 0.0 {
                            Some(index as usize - 1)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(slot) = slot.filter(|&i| i < u16::MAX as usize) {
                    if slot >= argv.len() {
                        argv.resize(slot + 1, Val::null());
                    }
                    argv[slot] = v;
                }
            }
        }
        Ok(argv)
    }

    /// min()/max(): the first extreme value itself (text compares as text), or null
    /// when there are none.
    /// `min()` / `max()` over a list of values (dd.exe, OpenDream Builtins/Max): numbers
    /// compare by value with null as 0, and on a tie a number beats null; text compares
    /// as text; null against text makes max take the later value and min null; text
    /// against a number is a type mismatch.
    fn extremum(&self, f: &Frame, min: bool, vals: Vec<Val>) -> Result<Val, String> {
        use std::cmp::Ordering;
        let mut best: Option<Val> = None;
        for v in vals {
            let Some(b) = best else {
                best = Some(v);
                continue;
            };
            let numeric = |x: Val| matches!(x.tag, 0x00 | 0x2A);
            let take = match (b.tag, v.tag) {
                (0x06, 0x06) => {
                    let ord = self.string_of(v.data).cmp(&self.string_of(b.data));
                    ord == if min { Ordering::Less } else { Ordering::Greater }
                }
                (0x00, 0x06) | (0x06, 0x00) => {
                    if min {
                        best = Some(Val::null());
                    }
                    // For max, the accumulator is the later source argument and
                    // dd.exe returns that one (max("", null) is null; max(null, "s")
                    // is "s"), so the accumulator stays.
                    false
                }
                _ if numeric(b) && numeric(v) => {
                    let ord = v.as_f32().partial_cmp(&b.as_f32()).unwrap_or(Ordering::Equal);
                    match ord {
                        Ordering::Equal => b.tag == 0x00 && v.tag == 0x2A,
                        o => o == if min { Ordering::Less } else { Ordering::Greater },
                    }
                }
                (0x06, _) | (_, 0x06) => return Err(self.compare_error(f, b, v)),
                _ => {
                    let ord = v.as_f32().partial_cmp(&b.as_f32()).unwrap_or(Ordering::Equal);
                    ord == if min { Ordering::Less } else { Ordering::Greater }
                }
            };
            if take {
                best = Some(v);
            }
        }
        Ok(best.unwrap_or_else(Val::null))
    }

    /// Resolve `a.b.c` to the field written and set the cache to its owner. A receiver
    /// that isn't an object is dd.exe's `Cannot modify null.c.`; writing anyway would
    /// land on src, which is where a field with no object receiver resolves.
    fn assignment_target(&self, f: &Frame, mut var: Var) -> Result<Var, String> {
        while let Var::SetCache(receiver, field) = var {
            let owner = self.read_var(f, &receiver)?;
            var = *field;
            self.write_receiver(f, owner, &var)?;
        }
        if let Var::Field(id) = var {
            self.observe_lighting_field(f, id);
        }
        Ok(var)
    }

    fn write_receiver(&self, f: &Frame, owner: Val, member: &Var) -> Result<(), String> {
        f.set_cache(owner);
        if let Var::Field(id) = *member {
            if matches!(owner.tag, 0x00 | 0x06 | 0x2A) {
                return Err(format!("Cannot modify {}.{}.", self.describe_arg(f, owner), self.string_of(id)));
            }
            if owner.tag == PROC_REF {
                return Err(format!("Cannot write to callee.{}.", self.string_of(id)));
            }
        }
        Ok(())
    }

    /// The normal var write, for runtime modules outside this file (animate()).
    pub(crate) fn assign_var(&self, f: &mut Frame, var: Var, value: Val, depth: usize) -> Result<(), String> {
        self.assign(f, var, value, depth)
    }

    pub(crate) fn assign(&self, f: &mut Frame, var: Var, value: Val, depth: usize) -> Result<(), String> {
        // Loop counters and scalar temporaries neither normalize a filter nor release a root.
        if let Var::Local(index) = var && value.tag == 0x2a && f.world.region_profile.is_none()
            && let Some(slot) = f.locals.get_mut(index) && !counted::tracked(*slot)
        {
            *slot = value;
            return Ok(());
        }
        let var = self.assignment_target(f, var)?;
        if matches!(var, Var::CacheIndex) && f.cache.get().tag == 0x28
            && f.world.vars_proxies.borrow().get(&f.cache.get().data).copied() == Some(VarProxy::Global)
        {
            return self.global_index_write(f, f.cache_key.get(), value);
        }
        if let Some(p) = &self.world.region_profile { p.var(f, &var, value, true); }
        // Storing a duplicate-name list proxy in a local resolves the stale inline
        // form; only the direct list read fails in animate() (animate T49/T55).
        let value = if matches!(var, Var::Local(_)) {
            self.normalise_inline_filter(f, value)
        } else {
            value
        };
        // Frame slots never go through an object's field, list or image setters.
        // set_var retains argument-list writes, GC barriers and region observations.
        if matches!(var, Var::Local(_) | Var::Arg(_) | Var::Cache | Var::CacheKey | Var::Src | Var::Usr | Var::Dot | Var::Global(_)) {
            set_var(f, var, value);
            return Ok(());
        }
        // An image a client shows sends 0x0035 when a visual var changes.
        let image_write = self.image_write_watch(f, &var);
        let holder_write = self.engine.bridge.light_trace.as_deref().and_then(|trace| {
            let Var::Field(field) = &var else { return None };
            let owner = field_target(f)? as u32;
            (trace.watches(owner) && self.string_text(*field) == crate::engine::lighting::names::HOLDER).then_some((trace, owner))
        });
        self.assign_resolved(f, var, value, depth)?;
        if let Some((trace, owner)) = holder_write {
            trace.event(self, owner, "dm_holder_write", Some(value));
        }
        if let Some(write) = image_write {
            self.image_write_done(f, write);
        }
        Ok(())
    }

    fn assign_resolved(&self, f: &mut Frame, var: Var, value: Val, depth: usize) -> Result<(), String> {
        let cache = f.cache.get();
        let class = (cache.tag == 0x29).then(|| f.heap().class_of(cache.data)).flatten();
        let filter_receiver = class.filter(|&class| self.is_filter_class(cache.data, class)).map(|_| cache);
        // Restrict the shortcut to regular atom/datum instances. Image tracking
        // wraps this method, and set_var still runs the heap and publication hooks.
        if let Var::Field(id) = var
            && let Some(class) = class
            && filter_receiver.is_none()
            && f.world.region_profile.is_none()
            && matches!(f.world.class_tags.get(class as usize), Some(0x08..=0x0b | 0x20))
            && !self.class_is_client(class) && !self.is_image_family(class) && !self.is_savefile(cache)
            && self.plain_field(class, id).ordinary_write
        {
            set_var(f, var, value);
            return Ok(());
        }
        if let Var::Field(id) = var && cache.tag == 0x29 && class.is_none() {
            return Err(format!("Cannot modify null.{}.", self.string_of(id)));
        }
        // A proxy to a filter that left its owner's list is stale. It still reads
        // its old fields, but dd.exe rejects writes through it with `bad filter`.
        if let Some(cache) = filter_receiver
            && matches!(var, Var::Field(_))
            && self.is_detached_filter(cache)
        {
            return Err("bad filter".into());
        }
        if self.is_filter_vars_access(f, &var) {
            return Err("filter argument vars not found".into());
        }
        if let Var::Field(_) = var {
            if let Some(cache) = filter_receiver {
                let resolved = self.resolve_filter_ref(f, cache);
                if resolved != cache {
                    f.set_cache(resolved);
                    let result = self.assign_resolved(f, var, value, depth);
                    f.set_cache(cache);
                    return result;
                }
            }
        }
        if let Var::Field(id) = var
            && let Some(receiver) = filter_receiver
        {
            return self.filter_write(f, receiver, id, value);
        }
        if f.cache.get() == WORLD {
            if matches!(var, Var::Field(id) if id == f.world.maxz_id) {
                return self.resize_z(f, value, depth);
            }
            if let Var::Field(id) = &var
                && (*id == f.world.maxx_id || *id == f.world.maxy_id)
            {
                return self.resize_world_dim(f, *id, value, depth);
            }
        }
        // `AL.len = n` on an alist: 0 (or a non-number) empties it; nothing else is allowed.
        if let Var::Field(id) = var
            && id == f.world.len_id
            && f.cache.get().tag == 0x28
            && f.lists().is_alist(f.cache.get().data)
        {
            if value.tag == 0x2A && value.as_f32() as i64 != 0 {
                return Err("length of strict associative list can only be set to 0".into());
            }
            f.lists().clear(f.cache.get().data);
            return Ok(());
        }
        if f.cache.get() == WORLD_CONTENTS {
            match var {
                Var::CacheIndex => return Err("cannot write to indexed value in this type of list".into()),
                Var::Field(id) if id == f.world.len_id => return Err("special list may not be cut".into()),
                _ => {}
            }
        }
        if is_typepath_list_default(f.cache.get()) && matches!(var, Var::CacheIndex) {
            return Err("cannot write to indexed value in this type of list".into());
        }
        if f.cache.get().tag == 0x06 && matches!(var, Var::CacheIndex) {
            return Err(text_index_write_error(f.cache_key.get()).into());
        }
        // Overlays lists: no indexed writes, and `len` may only shrink (dd.exe).
        if matches!(var, Var::CacheIndex) {
            let receiver = f.cache.get();
            let key = f.cache_key.get();
            if receiver.tag != 0x28 {
                if let Some(result) = self.call_operator_args(f, receiver, "[]=", &[key, value], depth)? {
                    let _ = result;
                    return Ok(());
                }
                return Err(if key.tag == 0x2a { "cannot write to indexed value in this type of list" } else { "bad index" }.into());
            }
            self.check_list_index(f)?;
            if f.world.contents.borrow().atom_of_view(receiver.data).is_some() {
                return Err("cannot write to indexed value in this type of list".into());
            }
            self.overlay_index_write(receiver)?;
        }
        if matches!(var, Var::Field(id) if id == f.world.len_id)
            && self.overlay_len_write(f, f.cache.get(), value)?
        {
            return Ok(());
        }
        match self.vis_assign(f, &var, value)? {
            super::vis::VisWrite::Pass => {}
            super::vis::VisWrite::Done => return Ok(()),
            super::vis::VisWrite::Store(normalized) => {
                set_var(f, var, normalized);
                return Ok(());
            }
        }
        // `P.x = 1` through a typepath value (dd.exe: "Cannot modify /obj/item.x.").
        let cache = f.cache.get();
        if let Var::Field(id) = var && cache.tag == PROC_REF {
            return Err(format!("Cannot write to callee.{}.", self.string_of(id)));
        }
        if let Var::Field(id) = var
            && matches!(cache.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | IMAGE_PATH)
            && let Some(path) = self.class_paths.get(cache.data as usize)
        {
            return Err(format!("Cannot modify {path}.{}.", self.string_of(id)));
        }
        if matches!(var, Var::CacheIndex) {
            self.check_list_index(f)?;
        }
        // Read-only built-ins, static appearances, special lists (builtin_vars.rs).
        if self.builtin_assign(f, &var, value)? {
            return Ok(());
        }
        if let Var::Field(id) = var
            && id == self.appearance_id()
            && let Some(owner) = field_target(f)
            && self.has_appearance_var(f, Val::object(owner as u32))
        {
            self.write_appearance(f, owner as u32, value);
            return Ok(());
        }
        // `A.transform = M` stores a copy, so changing M later leaves A alone
        // (dd.exe). Reads hand out a fresh copy too (transformread T1).
        let value = if matches!(var, Var::Field(id) if id == self.transform_id)
            && let Some(owner) = field_target(f)
            && self.has_appearance_var(f, Val::object(owner as u32))
        {
            if value.tag == 0 || (value.tag == 0x2a && value.as_f32() == 0.0) {
                Val::object(self.shared_transform.get())
            } else {
                self.matrix_components(f, value)
                    .and_then(|m| self.new_matrix(f, m))
                    .unwrap_or(value)
            }
        } else {
            value
        };
        // `A.icon = I` keeps a cache file of I as it is now (iconproc T36,
        // iconblend T15).
        let value = if matches!(value.tag, PIXELS | 0x29 | 0x0c)
            && matches!(var, Var::Field(id) if id == self.icon_field)
            && let Some(owner) = field_target(f)
            && self.has_appearance_var(f, Val::object(owner as u32))
        {
            self.appearance_icon(value)
        } else {
            value
        };
        // `A.overlays = x` keeps converted copies; null empties it (dd.exe).
        if let Some(list) = self.overlay_assign(f, &var, value) {
            set_var(f, var, list);
            return Ok(());
        }
        // `A.filters = x` keeps a list of copies; null empties it (dd.exe).
        if self.is_filters_var(f, &var)
            && let Some(owner) = field_target(f)
            && (value.tag == 0x00 || value.tag == 0x28 || self.is_filter(value))
        {
            let list = self.filters_list_for(f, owner as u32, value)?;
            set_var(f, var, list);
            return Ok(());
        }
        if let Var::Field(id) = var
            && let Some(owner) = field_target(f)
            && let Some(list) = self.client_images_field(f, owner as u32, id)
        {
            return self.assign_client_images(f, list, value);
        }
        if let Var::Field(id) = var
            && let Some(owner) = field_target(f)
            && self.assign_player_field(f, owner as u32, id, value, depth)?
        {
            return Ok(());
        }
        // `A.vars["key"] = value` reaches `assign_resolved` through Var::CacheIndex;
        // dispatch through the same field-write hook path as ListSet.
        if matches!(var, Var::CacheIndex) {
            let list = f.cache.get();
            let proxy = f.world.vars_proxies.borrow().get(&list.data).copied();
            if list.tag == 0x28
                && let Some(proxy) = proxy
            {
                let key = f.cache_key.get();
                if key.tag == 0x06 {
                    self.vars_write_field(f, proxy, key.data, value, depth)?;
                    return Ok(());
                }
                if key.tag == 0x2a {
                    return Err("cannot write to indexed value in this type of list".into());
                }
                return Err("bad index".into());
            }
        }
        if let Var::Field(id) = var
            && self.any_savefile()
            && let Some(owner) = field_target(f)
            && self.is_savefile(Val::object(owner as u32))
            && self.savefile_set_var(owner as u32, id, value)
        {
            return Ok(());
        }
        set_var(f, var, value);
        Ok(())
    }

    /// `L[i]` with a numeric index on an ordinary list must satisfy 1 <= i <= len, for
    /// reads and writes alike (checked against dd.exe: no implicit growth on write).
    /// Associative-only lists (alist), `vars` proxies, world and area contents views
    /// resolve numeric keys their own way and are left to `get_var` / `set_var`.
    fn check_list_index(&self, f: &Frame) -> Result<(), String> {
        list_index_in_bounds(f, f.cache.get(), f.cache_key.get())
    }

    fn text_index(&self, text: Val, index: Val) -> Result<Val, String> {
        if index.tag != 0x2a {
            return Err("bad index".into());
        }
        let index = index.as_f32() as usize;
        let text = self.string_of(text.data);
        if index == 0 || index > text.len() {
            return Err("list index out of bounds".into());
        }
        let character = text.get(index - 1..).and_then(|suffix| suffix.chars().next())
            .unwrap_or(char::REPLACEMENT_CHARACTER);
        Ok(Val { tag: 0x06, data: self.alloc_string(character.to_string()) })
    }

    fn is_saved_var(&self, f: &Frame, var: &Var) -> Result<Val, String> {
        let field = match var {
            Var::SetCache(base, member) => {
                f.set_cache(self.read_var(f, base)?);
                return self.is_saved_var(f, member);
            }
            Var::Field(id) => Some(*id),
            Var::CacheIndex if f.cache_key.get().tag == 0x06 => {
                let proxy = f.world.vars_proxies.borrow().get(&f.cache.get().data).copied();
                if let Some(VarProxy::Obj(owner)) = proxy {
                    f.set_cache(Val::object(owner));
                    Some(f.cache_key.get().data)
                } else { None }
            }
            _ => { self.read_var(f, var)?; None }
        };
        let saved = field.is_some_and(|id| {
            let receiver = f.cache.get();
            let class = if receiver.tag == 0x29 {
                f.heap().allocated_class(receiver.data).map(|c| c as usize)
            } else if matches!(receiver.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | IMAGE_PATH) {
                Some(receiver.data as usize)
            } else if receiver.tag == CLIENT_BUILTIN_VARS_TAG {
                f.world.client_class.map(|c| c as usize)
            } else {
                None
            };
            let Some(class) = class else { return false };
            if f.world.class_var_order.get(class).is_some_and(|vars| vars.contains(&id)) {
                return self.class_saved_vars.get(class).is_some_and(|vars| vars.contains(&id));
            }
            matches!(self.string_of(id).as_str(),
                "name" | "desc" | "suffix" | "text" | "icon" | "icon_state" |
                "luminosity" | "opacity" | "density" | "dir" | "cd" | "eof" |
                "gender" | "sight" | "key" | "contents" | "tag" | "overlays" |
                "underlays" | "layer" | "mouse_drop_zone" | "screen_loc" | "see_in_dark" |
                "infra_luminosity" | "invisibility" | "see_invisible" | "see_infrared" |
                "pixel_x" | "pixel_y" | "pixel_step_size" | "pixel_z" | "bounds" |
                "step_x" | "step_y" | "step_size" | "glide_size" | "maptext" |
                "maptext_width" | "maptext_height" | "transform" | "alpha" | "color" |
                "blend_mode" | "maptext_x" | "maptext_y" | "plane" | "appearance_flags" |
                "pixel_w" | "vis_contents" | "filters" | "render_source" | "render_target" |
                "vis_flags" | "icon_w" | "icon_z")
        });
        Ok(Val::num(f32::from(saved)))
    }

    /// Names whose field reads have behaviour beyond `slot.fields`/class defaults.
    /// A plain datum with one of these falls through to the full gate chain.
    const NON_PLAIN_FIELD_NAMES: &'static [&'static str] = &[
        "len", "vars", "type", "parent_type", "contents", "x", "y", "z", "size",
        "appearance", "transform", "icon", "overlays", "underlays", "verbs", "filters",
        "vis_flags", "vis_contents", "vis_locs", "group", "locs", "key", "ckey", "tag", "pixloc",
        "dir", "loc", "fps", "tick_lag", "color",
    ];

    pub(super) fn is_plain_field(&self, class_id: u32, field: u32) -> bool {
        let class = class_id as usize;
        let rows = self.plain_class_fields.rows.get_or_init(|| {
            let count = self.world.class_var_order.len().max(self.world.class_defaults.len());
            (0..count).map(|_| std::cell::OnceCell::new()).collect()
        });
        let Some(row) = rows.get(class) else { return false };
        row.get_or_init(|| {
            let declared = self.world.class_var_order.get(class).into_iter().flatten().copied();
            let defaults = self.world.class_defaults.get(class).into_iter().flatten().map(|&(id, _)| id);
            declared.chain(defaults).filter(|&id| self.strings.get(id as usize)
                .is_none_or(|name| !Self::NON_PLAIN_FIELD_NAMES.contains(&name.as_str()))).collect()
        }).contains(&field)
    }

    /// Cache only immutable metadata. Every read still consults the current receiver,
    /// bound storage and instance overrides, even for an explicit null.
    fn plain_field(&self, class: u32, field: u32) -> FieldDefault {
        const SLOTS: usize = 2048;
        let recent = self.plain_class_fields.recent.get_or_init(|| {
            (0..SLOTS).map(|_| std::cell::Cell::new(None)).collect()
        });
        let slot = &recent[(class.wrapping_mul(31) ^ field) as usize % SLOTS];
        if let Some(hit) = slot.get() && hit.class == class && hit.field == field {
            return hit;
        }
        let value = self.is_plain_field(class, field).then(|| {
            class_default_value(&self.world.class_defaults, &self.world.class_tags, class, field)
                .unwrap_or_else(Val::null)
        });
        let ordinary_write = value.is_some() && field != self.client_field && self.strings.get(field as usize)
            .is_some_and(|name| !super::builtin_vars::is_rule_var(name));
        let entry = FieldDefault { class, field, value, ordinary_write };
        slot.set(Some(entry));
        entry
    }

    #[inline]
    fn frame_operand(&self, f: &Frame, words: &[u32], pc: usize) -> Option<(Val, usize)> {
        use crate::bytecode::*;
        let token = *words.get(pc)?;
        let value = match token {
            AM_SRC => f.src,
            AM_USR => f.usr,
            AM_DOT => f.dot,
            AM_CACHE => f.cache.get(),
            AM_CACHE_KEY => f.cache_key.get(),
            AM_LOCAL | AM_ARG => {
                let index = words.get(pc + 1).copied().unwrap_or(0) as usize;
                let value = if token == AM_ARG { f.argument(index) }
                    else { f.locals.get(index).copied().unwrap_or_else(Val::null) };
                return Some((value, pc + 2));
            }
            _ => return None,
        };
        Some((value, pc + 1))
    }

    #[inline]
    pub(super) fn live_operand(&self, f: &Frame, value: Val) -> Val {
        self.check_gc_read(f, value);
        if value.tag == 0x28 && f.lists().is_dead(value.data) { Val::null() } else { value }
    }

    /// Decode the common set_cache(frame slot, field) operand without constructing
    /// a recursive Var. Profiling still visits each component of the original operand.
    fn frame_member_operand(&self, f: &Frame, words: &[u32], pc: &mut usize) -> Option<(Val, Var)> {
        if words.get(*pc) != Some(&crate::bytecode::AM_SET_CACHE) || f.world.region_profile.is_some() {
            return None;
        }
        let (base, next) = self.frame_operand(f, words, *pc + 1)?;
        let field = *words.get(next)?;
        if crate::bytecode::is_access_modifier(field) { return None; }
        *pc = next + 1;
        Some((self.live_operand(f, base), Var::Field(field & !0x1000_0000)))
    }

    /// A method on src, a local or an argument needs no boxed SetCache operand.
    fn call_operand(&self, f: &Frame, words: &[u32], pc: &mut usize) -> (Var, Option<Val>) {
        use crate::bytecode::*;
        if words.get(*pc) == Some(&AM_SET_CACHE) && f.world.region_profile.is_none() && !self.debug.mi
            && let Some((base, next)) = self.frame_operand(f, words, *pc + 1)
            && let Some(&kind) = words.get(next)
            && matches!(kind, AM_STATIC_PROC | AM_STATIC_VERB | AM_DYNAMIC_PROC | AM_DYNAMIC_VERB)
        {
            *pc = next;
            return (decode_var(words, pc), Some(self.live_operand(f, base)));
        }
        (decode_var(words, pc), None)
    }

    fn read_operand(&self, f: &Frame, words: &[u32], pc: &mut usize) -> Result<Val, String> {
        if f.world.region_profile.is_none() && let Some((value, next)) = self.frame_operand(f, words, *pc) {
            *pc = next;
            return Ok(self.live_operand(f, value));
        }
        if let Some((receiver, member)) = self.frame_member_operand(f, words, pc) {
            return self.read_on_receiver(f, receiver, &member);
        }
        if let Some(&id) = words.get(*pc) && !crate::bytecode::is_access_modifier(id) {
            *pc += 1;
            return self.read_var(f, &Var::Field(id & !0x1000_0000));
        }
        // The usual receiver.member read consumes both operands immediately.
        // The region profiler also records the composite SetCache operand.
        if words.get(*pc) == Some(&crate::bytecode::AM_SET_CACHE) && self.world.region_profile.is_none() {
            *pc += 1;
            let base = decode_var(words, pc);
            let member = decode_var(words, pc);
            return self.read_member(f, &base, &member);
        }
        self.read_var(f, &decode_var(words, pc))
    }

    /// Called only where DM can observe the receiver's object or appearance identity.
    /// The map serializer, lighting renderer and cleanup index keep using raw heap reads.
    fn observe_lighting_field(&self, f: &Frame, field: u32) {
        if !self.world.has_planned_light_holders.get() {
            return;
        }
        let observed = self.world.atom_field(field).map_or_else(
            || crate::engine::lighting::names::is_holder_read(self.string_text(field).as_ref()),
            |f| f.has(AtomField::HOLDER),
        );
        if !observed { return; }
        let receiver = f.cache.get();
        // These receivers have their own native fields or class defaults. Other
        // bare operands use field_target, including cache-less writes to src.
        if receiver == WORLD || matches!(receiver.tag, 0x08..=0x0b | 0x20 | VEC_TAG | super::appearance::APPEARANCE | super::proc_refs::PROC_REF) {
            return;
        }
        let Some(owner) = field_target(f) else { return };
        if !crate::engine::tiles::is_tile(owner as u32) { return; }
        crate::engine::lighting::materialize_holder(self, owner as u32);
    }

    pub(super) fn observe_lighting_turf(&self, owner: Val) {
        if self.world.has_planned_light_holders.get() && owner.tag == 0x29 && crate::engine::tiles::is_tile(owner.data) {
            crate::engine::lighting::materialize_holder(self, owner.data);
        }
    }

    /// Admission checks the exact holder and rules out DM instance initializers. The
    /// registered receiver and installed appearance already exist. This transfer runs
    /// without calling DM, yielding or admitting a second observer halfway through.
    pub(crate) fn allocate_lighting_holder(&self, class: u32, turf: u32, mask: Val) -> Val {
        let holder = Val::object(self.heap().alloc(class, &[(self.type_field, Val { tag: 0x20, data: class })]));
        let tile = Val::object(turf);
        self.set_field_by_name(holder, crate::engine::lighting::names::HOLDER_TURF, tile);
        self.set_field_by_name(holder, crate::engine::lighting::names::HOLDER_MASK, mask);
        self.set_field_by_name(tile, crate::engine::lighting::names::HOLDER, holder);
        if let Some(trace) = &self.engine.bridge.light_trace {
            trace.event(self, turf, "native_holder_create", Some(holder));
        }
        holder
    }

    fn read_member(&self, f: &Frame, base: &Var, member: &Var) -> Result<Val, String> {
        let receiver = self.read_var(f, base)?;
        self.read_on_receiver(f, receiver, member)
    }

    fn read_on_receiver(&self, f: &Frame, receiver: Val, member: &Var) -> Result<Val, String> {
        f.set_cache(receiver);
        if receiver.tag == 0 && let Var::Field(id) = *member {
            return Err(format!("Cannot read null.{}", self.string_of(id)));
        }
        self.read_var(f, member)
    }

    pub(crate) fn read_var(&self, f: &Frame, var: &Var) -> Result<Val, String> {
        #[cfg(feature = "vm-counters")]
        if matches!(var, Var::Field(_)) { vm_count!(field_reads); }
        if matches!(var, Var::Field(_) | Var::CacheIndex) { self.check_gc_read(f, f.cache.get()); }
        let value = self.read_var_inner(f, var)?;
        if let Some(p) = &self.world.region_profile { p.var(f, var, value, false); }
        Ok(value)
    }

    fn read_var_inner(&self, f: &Frame, var: &Var) -> Result<Val, String> {
        // Frame operands have no field or receiver semantics. get_var also
        // records the operand for the region profiler and honors a realized args list.
        if matches!(var, Var::Local(_) | Var::Arg(_) | Var::Src | Var::Usr | Var::Dot | Var::Cache | Var::CacheKey | Var::Args | Var::Global(_)) {
            let value = get_var(f, var);
            return Ok(self.live_operand(f, value));
        }
        if matches!(var, Var::CacheIndex) && f.cache.get().tag == 0x28
            && f.world.vars_proxies.borrow().get(&f.cache.get().data).copied() == Some(VarProxy::Global)
        {
            return self.global_var_read(f, f.cache_key.get());
        }
        if matches!(var, Var::Caller | Var::Callee) {
            return Ok(self.active_proc_ref(f, matches!(var, Var::Caller)));
        }
        if let Var::Field(id) = *var {
            if f.cache.get().tag == 0 {
                return Err(format!("Cannot read null.{}", self.string_of(id)));
            }
            // stddef's /icon procs operate on src.icon. A native icon handle
            // already refers to that storage and shares it with all aliases.
            if f.cache.get().tag == PIXELS && id == self.icon_field && f.cache.get() == f.src
                && self.proc_paths.get(self.exec.cur_proc.get()).is_some_and(|path| path.starts_with("/icon/"))
            {
                return Ok(f.cache.get());
            }
            self.observe_lighting_field(f, id);
        }
        if let Var::Field(id) = *var && f.cache.get().tag == 0x29 {
            let receiver = f.cache.get();
            let heap = f.heap();
            let mut filter = false;
            if let Some(out) = heap.plain_field_if(receiver.data, id, |class| {
                filter = self.is_filter_class(receiver.data, class);
                if filter { return None; }
                let eligible = match f.world.class_tags.get(class as usize) {
                    Some(0x20) => !self.class_is_client(class) && !self.is_image_family(class) && !self.is_savefile(receiver),
                    Some(0x08..=0x0b) => f.world.region_profile.is_none(),
                    _ => false,
                };
                if eligible { self.plain_field(class, id).value } else { None }
            }) {
                return Ok(self.live_operand(f, out));
            }
            if filter {
                let resolved = self.resolve_filter_ref(f, receiver);
                if resolved == receiver { return self.filter_read(f, receiver, id); }
                f.set_cache(resolved);
                let result = self.read_var(f, var);
                f.set_cache(receiver);
                return result;
            }
            if !heap.exists(receiver.data) {
                return Err(format!("Cannot read null.{}", self.string_of(id)));
            }
        }
        if let Var::Field(id) = *var && f.cache.get().tag == super::proc_refs::PROC_REF {
            return self.proc_ref_var(f.cache.get(), id);
        }
        if let Var::IsSaved(inner) = var {
            return self.is_saved_var(f, inner);
        }
        if is_typepath_list_default(f.cache.get()) {
            match var {
                Var::CacheIndex => return Err("cannot read from list".into()),
                Var::Field(id) if *id == f.world.len_id => {
                    return Err("Cannot read .len".into());
                }
                _ => {}
            }
        }
        if matches!(var, Var::CacheIndex) && f.cache.get().tag == 0x06 {
            return self.text_index(f.cache.get(), f.cache_key.get());
        }
        // Filters do not have the generic `vars` pseudo-list: dd.exe treats `vars`
        // as an unknown filter argument and throws before any index is used.
        if matches!(var, Var::CacheIndex) && self.is_filter_vars_access(f, var) {
            return Err("filter argument vars not found".into());
        }
        if let Var::SetCache(base, member) = var {
            return self.read_member(f, base, member);
        }
        if matches!(var, Var::CacheIndex) {
            self.check_list_index(f)?;
        }
        // initial() of anything but a field is its current value, except
        // `initial(D.vars["A"])`, which is A's class default (dd.exe).
        if let Var::Initial(inner) = var {
            match &**inner {
                Var::Field(_) => {}
                Var::SetCache(base, member) => {
                    let receiver = self.read_var(f, base)?;
                    f.set_cache(receiver);
                    return self.read_var(f, &Var::Initial(member.clone()));
                }
                Var::CacheIndex => {
                    let list = f.cache.get();
                    let key = f.cache_key.get();
                    let proxy = (list.tag == 0x28).then(|| f.world.vars_proxies.borrow().get(&list.data).copied()).flatten();
                    if key.tag == 0x06 && let Some(VarProxy::Obj(owner)) = proxy {
                        f.set_cache(Val::object(owner));
                        let value = self.read_var(f, &Var::Initial(Box::new(Var::Field(key.data))));
                        f.set_cache(list);
                        return value;
                    }
                    return self.read_var(f, inner);
                }
                other => return self.read_var(f, other),
            }
        }
        if let Var::Initial(inner) = var
            && let Var::Field(id) = **inner
            && (id == self.type_field || id == f.world.parent_type_id)
        {
            return Ok(self.initial_type_var(f, id == f.world.parent_type_id));
        }
        if let Var::Initial(inner) = var
            && let Var::Field(id) = **inner
            && let Some(value) = self.initial_builtin_quirk(f, id)
        {
            return Ok(value);
        }
        self.ensure_overlay_list(f, var);
        if let Var::Field(id) = *var
            && id == f.world.parent_type_id
            && f.cache.get().tag == 0x29
            && let Some(datum) = self.root_parented_datum(f, f.cache.get().data)
        {
            return Ok(datum);
        }
        if let Var::Field(id) = *var {
            let cache = f.cache.get();
            if self.is_savefile(cache) && let Some(v) = self.savefile_var(f, cache.data, id) {
                return Ok(v);
            }
            if id == f.world.vars_id && cache.tag == 0x29 {
                let path = self.builtin_types.borrow().get(&cache.data).map(|t| t.path.clone()).or_else(|| {
                    let class = f.heap().class_of(cache.data)?;
                    self.class_paths.get(class as usize).cloned()
                });
                if let Some((names, class_vars)) = path.and_then(|p| self.builtin_vars_order(&p)) {
                    let prefix: Vec<u32> = names.iter().map(|n| self.alloc_string((*n).to_owned())).collect();
                    return Ok(make_vars_list_with(f, &prefix, class_vars));
                }
            }
            // A procpath value (tag 0x26) resolves its readable metadata from
            // the DMB proc table; unset string ids use 0xFFFF even in large-id
            // worlds, `invisibility` is signed `ext_byte`, `type` is the proc
            // path text string, and any other field reads null (dd.exe).
            if cache.tag == 0x26 && let Some(info) = self.procs.get(cache.data as usize) {
                let text = |sid: u32| if sid == 0xFFFF || sid == u32::MAX {
                    Val::null()
                } else {
                    Val { tag: 0x06, data: sid }
                };
                return Ok(match self.string_of(id).as_str() {
                    "name" => text(info.name),
                    "desc" => text(info.desc),
                    "category" => text(info.verb_cat),
                    "invisibility" => Val::num(f32::from(info.ext_byte as i8)),
                    "type" => self.proc_paths.get(cache.data as usize).map_or_else(Val::null, |p| {
                        Val { tag: 0x06, data: self.alloc_string(p.clone()) }
                    }),
                    _ => Val::null(),
                });
            }
            if cache == WORLD && self.string_of(id) == "cache_lifespan" {
                return Err("Cannot read from world.cache_lifespan.".into());
            }
            if cache.tag == super::appearance::APPEARANCE {
                return Ok(self.appearance_field_owned(f, cache, id));
            }
            if id == self.appearance_id() {
                let owner = field_target(f).map_or_else(Val::null, |o| Val::object(o as u32));
                if self.has_appearance_var(f, owner) {
                    return Ok(self.read_appearance(f, owner));
                }
            }
        }
        if matches!(var, Var::CacheIndex) {
            let list = f.cache.get();
            let key = f.cache_key.get();
            if list.tag == 0x28 && key.tag == 0x06
                && let Some(proxy) = f.world.vars_proxies.borrow().get(&list.data).copied()
            {
                let mut out = self.vars_read_field(f, proxy, key.data)?;
                if let VarProxy::Obj(owner) = proxy
                    && key.data == self.transform_id
                    && self.has_appearance_var(f, Val::object(owner))
                {
                    if out.tag == 0 {
                        out = Val::object(self.shared_transform.get());
                    }
                    if let Some(copy) = self.copy_matrix_value(f, out) {
                        out = copy;
                    }
                }
                self.check_gc_read(f, out);
                if out.tag == 0x28 && f.lists().is_dead(out.data) {
                    return Ok(Val::null());
                }
                return Ok(out);
            }
        }
        let field_id = match var {
            Var::Field(id) => Some(*id),
            Var::Initial(inner) => match &**inner {
                Var::Field(id) => Some(*id),
                _ => None,
            },
            _ => None,
        };
        // `A.vars["transform"]` reaches get_var through the vars proxy, so it has
        // neither a Field id nor a field target. Recover the owner from the proxy.
        let vars_transform = matches!(var, Var::CacheIndex)
            && f.cache.get().tag == 0x28
            && f.cache_key.get().tag == 0x06
            && f.cache_key.get().data == self.transform_id
            && f.world.vars_proxies.borrow().get(&f.cache.get().data).copied().is_some();
        let is_transform = field_id == Some(self.transform_id) || vars_transform;
        let transform_owner = if vars_transform {
            f.world.vars_proxies.borrow().get(&f.cache.get().data).copied().and_then(|proxy| match proxy {
                VarProxy::Obj(owner) => Some(Val::object(owner)),
                VarProxy::World | VarProxy::Global => None,
            })
        } else {
            is_transform
                .then(|| field_target(f).map(|owner| Val::object(owner as u32)))
                .flatten()
        };
        let mut out = get_var(f, var);
        if out.tag == 0 && let Var::Field(id) = *var {
            let receiver = f.cache.get();
            if receiver.tag == 0x29 && !self.builtin_types.borrow().contains_key(&receiver.data) {
                let heap = f.heap();
                if let Some(class) = heap.allocated_class(receiver.data)
                    && heap.own(receiver.data, id).is_none()
                    && !vars_known(f, class as usize, id)
                    && !(self.is_image_family(class) && (self.is_image_visual_var(id) || self.is_image_appearance_var(id)))
                {
                    let name = self.string_of(id);
                    // Verb construction uses the first compiled spelling of "verbs".
                    let detached = class == DELETED_CLASS
                        && (name != "verbs" || self.string_ids("verbs").first() == Some(&id))
                        && self.field_by_name(receiver, &name).is_some();
                    if !detached {
                        let path = self.class_paths.get(class as usize).map_or("", String::as_str);
                        return Err(format!("undefined variable {path}/var/{name}"));
                    }
                }
            }
        }
        if is_transform && out.tag == 0 && transform_owner.is_some_and(|owner| self.has_appearance_var(f, owner)) {
            out = Val::object(self.shared_transform.get());
        }
        // A list that died with its owner reads as null (dd.exe, probe vislists).
        self.check_gc_read(f, out);
        if out.tag == 0x28 && f.lists().is_dead(out.data) {
            return Ok(Val::null());
        }
        // An appearance var read returns a new matrix every time (dd.exe,
        // transformread T1-T11). The old shared-range check only covered the
        // identity and compiled class transforms, so TG's storage animation
        // mutated the atom's own matrix instead of a temporary.
        if is_transform
            && transform_owner.is_some_and(|owner| self.has_appearance_var(f, owner))
            && let Some(copy) = self.copy_matrix_value(f, out)
        {
            return Ok(copy);
        }
        // A colour matrix reads as a new list each time, so writing into it leaves the
        // atom's (and its class's) value alone (dd.exe, compiledbuiltins T15). dd.exe
        // refuses writes into a run-time colour matrix list; rustyond copies that too.
        if out.tag == 0x28
            && !is_typepath_list_default(out)
            && let Some(id) = field_id
            && self.strings.get(id as usize).is_some_and(|s| s == "color")
            && (f.cache.get().tag == 0x29 || matches!(var, Var::Initial(_)))
        {
            return Ok(Val { tag: 0x28, data: f.lists().copy(out.data, None) });
        }
        Ok(out)
    }

    pub(super) fn vars_read_field(&self, f: &Frame, proxy: VarProxy, name: u32) -> Result<Val, String> {
        match proxy {
            VarProxy::Obj(owner) => {
                let target = Val::object(owner);
                if let Some(class) = f.heap().class_of(owner) {
                    let field_name = self.string_of(name);
                    if let Some((_, slot, flag)) = self.class_var_decl(class as usize, &field_name)
                        && (flag == 1 || (flag & 2) != 0)
                        && let Some(&val) = f.world.globals.borrow().get(slot)
                    {
                        return Ok(val);
                    }
                }
                if name == self.appearance_id() && self.has_appearance_var(f, target) {
                    return Ok(self.read_appearance(f, target));
                }
                if self.is_savefile(target)
                    && let Some(v) = self.savefile_var(f, owner, name)
                {
                    return Ok(v);
                }
                let cache = f.cache.replace(target);
                self.ensure_vis_field(f, name);
                self.ensure_overlay_list(f, &Var::Field(name));
                f.set_cache(cache);
                let out = if name == f.world.parent_type_id {
                    self.root_parented_datum(f, owner)
                        .unwrap_or_else(|| vars_value(f, proxy, name))
                } else {
                    vars_value(f, proxy, name)
                };
                if out.tag == 0x28
                    && self.strings.get(name as usize).is_some_and(|s| s == "color")
                {
                    return Ok(Val { tag: 0x28, data: f.lists().copy(out.data, None) });
                }
                Ok(out)
            }
            VarProxy::World => {
                if self.string_of(name) == "cache_lifespan" {
                    return Err("Cannot read from world.cache_lifespan.".into());
                }
                Ok(vars_value(f, proxy, name))
            }
            VarProxy::Global => Ok(vars_value(f, proxy, name)),
        }
    }

    pub(super) fn vars_write_field(
        &self,
        f: &mut Frame,
        proxy: VarProxy,
        name: u32,
        value: Val,
        depth: usize,
    ) -> Result<(), String> {
        if let Some(p) = &f.world.region_profile {
            p.proxy(f, proxy, name, value, true);
        }
        match proxy {
            VarProxy::Global => {
                self.global_index_write(f, Val { tag: 0x06, data: name }, value)
            }
            VarProxy::World => {
                if !self.builtin_vars_write(f, proxy, name, value)? {
                    vars_set(f, proxy, name, value);
                }
                Ok(())
            }
            VarProxy::Obj(owner) => {
                let target = Val::object(owner);
                if let Some(class) = f.heap().class_of(owner) {
                    let field_name = self.string_of(name);
                    if let Some((owner_class, slot, flag)) = self.class_var_decl(class as usize, &field_name) {
                        if flag & 2 != 0 {
                            let path = self.class_paths.get(owner_class).map_or("", String::as_str);
                            return Err(format!("Cannot write to {path}/var/const/{field_name}"));
                        }
                        if flag == 1 {
                            let mut globals = f.world.globals.borrow_mut();
                            if let Some(cell) = globals.get_mut(slot) {
                                let old = *cell;
                                *cell = value;
                                drop(globals);
                                super::refcount::counted::track_replace(&f.world.ref_counts, Some(old), Some(value));
                                super::refcount::RefCounts::guard_dirty_global(&f.world.ref_counts, slot);
                            }
                            return Ok(());
                        }
                    }
                }
                let field_var = Var::Field(name);
                // Match direct `A.var = value` hooks: vis, read-only/builtin,
                // appearance, transform, icon, overlays, filters, client images,
                // player linkage, and savefiles.
                let saved_cache = f.cache.replace(target);
                let vis_res = self.vis_assign(f, &field_var, value);
                f.set_cache(saved_cache);
                let value = match vis_res? {
                    super::vis::VisWrite::Pass => value,
                    super::vis::VisWrite::Done => return Ok(()),
                    super::vis::VisWrite::Store(normalized) => {
                        vars_set(f, proxy, name, normalized);
                        return Ok(());
                    }
                };
                if self.builtin_vars_write(f, proxy, name, value)? {
                    return Ok(());
                }
                if name == self.appearance_id() && self.has_appearance_var(f, target) {
                    self.write_appearance(f, owner, value);
                    return Ok(());
                }
                let value = if name == self.transform_id && self.has_appearance_var(f, target) {
                    if value.tag == 0 || (value.tag == 0x2a && value.as_f32() == 0.0) {
                        Val::object(self.shared_transform.get())
                    } else {
                        self.matrix_components(f, value)
                            .and_then(|m| self.new_matrix(f, m))
                            .unwrap_or(value)
                    }
                } else {
                    value
                };
                let value = if name == self.icon_field
                    && matches!(value.tag, PIXELS | 0x29 | 0x0c)
                    && self.has_appearance_var(f, target)
                {
                    self.appearance_icon(value)
                } else {
                    value
                };
                let saved_cache = f.cache.replace(target);
                let overlay_list = self.overlay_assign(f, &field_var, value);
                f.set_cache(saved_cache);
                if let Some(list) = overlay_list {
                    vars_set(f, proxy, name, list);
                    return Ok(());
                }
                if name == self.filters_id()
                    && (value.tag == 0x00 || value.tag == 0x28 || self.is_filter(value))
                {
                    let list = self.filters_list_for(f, owner, value)?;
                    vars_set(f, proxy, name, list);
                    return Ok(());
                }
                if let Some(list) = self.client_images_field(f, owner, name) {
                    return self.assign_client_images(f, list, value);
                }
                if self.assign_player_field(f, owner, name, value, depth)? {
                    return Ok(());
                }
                if self.any_savefile()
                    && self.is_savefile(target)
                    && self.savefile_set_var(owner, name, value)
                {
                    return Ok(());
                }
                vars_set(f, proxy, name, value);
                Ok(())
            }
        }
    }

    /// `x.parent_type` of an instance of a built-in datum class the DMB parents to the
    /// root. dd.exe reports /datum for the classes in `ROOT_PARENTED_DATUMS`
    /// (tests/probes_diff/generator T1, T26, particlesdefaults T3); /savefile and
    /// /datum itself report null, and other root classes are left alone.
    fn root_parented_datum(&self, f: &Frame, object: u32) -> Option<Val> {
        let class = f.heap().class_of(object)? as usize;
        let path = self.class_paths.get(class)?;
        if !ROOT_PARENTED_DATUMS.contains(&path.as_str()) {
            return None;
        }
        let parent = *self.world.class_parents.get(class)?;
        if parent != 0xFFFF && (parent as usize) < self.class_paths.len() {
            return None;
        }
        let datum = self.class_paths.iter().position(|p| p == "/datum")?;
        Some(Val { tag: 0x20, data: datum as u32 })
    }

    /// `initial()` of built-in atom and image vars whose class value is not what an instance
    /// reads (dd.exe, probe `compiledbuiltins`): `initial(animate_movement)` and
    /// `initial(override)` are null, and a mob's `initial(sight)` is the whole
    /// sight word from the mob type table, `see_infrared` at bit 16 included.
    fn initial_builtin_quirk(&self, f: &Frame, id: u32) -> Option<Val> {
        let subject = f.cache.get();
        let class = if subject.tag == 0x29 {
            f.heap().class_of(subject.data)?
        } else if matches!(subject.tag, 0x08 | 0x09 | 0x0A | 0x0B | IMAGE_PATH) {
            subject.data
        } else {
            return None;
        };
        let tag = f.world.class_path_tag(class as usize);
        if !matches!(tag, 0x08..=0x0B | IMAGE_PATH) {
            return None;
        }
        match self.strings.get(id as usize).map(String::as_str) {
            Some("animate_movement" | "override") => Some(Val::null()),
            Some("sight") if tag == 0x08 => {
                let vision = self.mob_vision.get(class as usize).copied().flatten()?;
                Some(Val::num(vision.word as f32))
            }
            _ => None,
        }
    }

    /// `initial(x.type)` / `initial(x.parent_type)`, which is also what `T::type` and
    /// `T::parent_type` compile to, on an instance or a type path. These are built-in
    /// vars of the class itself, not entries in its default-var table (checked against
    /// dd.exe: `/datum/component::parent_type` is `/datum`).
    fn initial_type_var(&self, f: &Frame, parent: bool) -> Val {
        let subject = f.cache.get();
        let class = if subject.tag == 0x29 {
            f.heap().allocated_class(subject.data).map(|class| class as usize)
        } else if matches!(subject.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | IMAGE_PATH) {
            Some(subject.data as usize)
        } else if subject.tag == CLIENT_BUILTIN_VARS_TAG {
            f.world.client_class.map(|class| class as usize)
        } else {
            None
        };
        let Some(mut cid) = class else { return Val::null() };
        if parent {
            match f.world.class_parents.get(cid) {
                Some(&p) if p != 0xFFFF && (p as usize) < self.class_paths.len()
                    && !matches!(self.class_paths[p as usize].as_str(), "" | "/") => cid = p as usize,
                _ => return Val::null(),
            }
        }
        Val { tag: f.world.class_path_tag(cid), data: cid as u32 }
    }

}

/// Bounds check for `L[i]` with a numeric `i` on an ordinary list: 1 <= i <= len(L),
/// for reads and writes alike (dd.exe raises "list index out of bounds"; a write never
/// grows the list). alists, `vars` proxies, world and area contents views, and numbers
/// stored as associative keys are resolved by the callers' own paths and pass here.
/// Resolves splicetext() Start/End (1-based, already truncated) into a 0-based cut range
/// `[s, e)` over `len` units, following dd.exe (tests/probes_diff/splicetext):
/// negative counts back from the end, 0 means past the end, and everything clamps to
/// `1..=len+1`. Unlike the DM reference says, End before Start is a runtime error, not a
/// swap. splicetext_char() on non-ASCII text is the exception: there a reversed End cuts
/// to the end of the text instead.
fn splice_bounds(len: usize, start: i64, end: i64, reversed_cuts_to_end: bool) -> Result<(usize, usize), String> {
    let past_end = len as i64 + 1;
    let resolve = |p: i64| {
        let p = if p < 0 { past_end + p } else if p == 0 { past_end } else { p };
        p.clamp(1, past_end)
    };
    let s = resolve(start);
    let mut e = resolve(end);
    if e < s {
        if !reversed_cuts_to_end {
            return Err("bad text or out of bounds".into());
        }
        e = past_end;
    }
    Ok((s as usize - 1, e as usize - 1))
}

fn list_index_in_bounds(f: &Frame, lst: Val, idx: Val) -> Result<(), String> {
    if lst.tag != 0x28 || idx.tag != 0x2a || lst == WORLD_CONTENTS {
        return Ok(());
    }
    if f.lists().is_alist(lst.data) {
        return Ok(());
    }
    let atom_view = f.world.contents.borrow().atom_of_view(lst.data);
    let len = if let Some((owner, kind)) = atom_view {
        if kind == 0x0b {
            return Ok(());
        }
        f.world.contents.borrow().atom_items_len(owner)
    } else {
        f.lists().len(lst.data)
    };
    let i = idx.as_f32();
    if !(i >= 1.0) || i as usize > len {
        return Err("list index out of bounds".into());
    }
    Ok(())
}

/// block(x1, y1, z1, x2, y2, z2): an end coordinate that is omitted or not a number
/// is the matching start coordinate (DM reference; dd.exe, probe `viewrules`).
fn pop_block_coords(stack: &mut Vec<Val>) -> ((i32, i32, i32), (i32, i32, i32)) {
    let mut pop = || stack.pop().unwrap_or(Val::null());
    let (z2, y2, x2, z1, y1, x1) = (pop(), pop(), pop(), pop(), pop(), pop());
    let start = |v: Val| v.as_f32() as i32;
    let end = |v: Val, s: Val| if v.tag == 0x2A { v.as_f32() as i32 } else { start(s) };
    ((start(x1), start(y1), start(z1)), (end(x2, x1), end(y2, y1), end(z2, z1)))
}


fn roll_dice(vm: &Vm<'_>, dice: f32, sides: f32) -> f32 {
    let count = dice.trunc();
    if !count.is_finite() || count <= 0.0 {
        return 0.0;
    }
    let count = count.min(1_000_000.0) as i64;
    let hi = sides.trunc();
    let n = if hi.is_finite() { hi.max(1.0) as f32 } else { 1.0 };
    let mut sum = 0.0f32;
    for _ in 0..count {
        sum += 1.0 + (vm.next_rand() * n) as i64 as f32;
    }
    sum
}

fn roll_text(vm: &Vm<'_>, text: &str) -> Result<f32, String> {
    let invalid = || "Invalid dice value.".to_string();
    if let Some(dpos) = text.find('d') {
        let left = &text[..dpos];
        let rest = &text[dpos + 1..];
        let dice: i64 = if left.is_empty() {
            0
        } else {
            left.parse::<i64>().map_err(|_| invalid())?
        };
        let bytes = rest.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let sides: i64 = if i == 0 {
            0
        } else {
            rest[..i].parse::<i64>().map_err(|_| invalid())?
        };
        let mut modifier = 0i64;
        if i < rest.len() {
            let sign = bytes[i];
            if sign != b'+' && sign != b'-' {
                return Err(invalid());
            }
            let num_part = &rest[i + 1..];
            let mut j = 0usize;
            while j < num_part.len() && num_part.as_bytes()[j].is_ascii_digit() {
                j += 1;
            }
            if j != num_part.len() {
                return Err(invalid());
            }
            let value = if j == 0 {
                0
            } else {
                num_part.parse::<i64>().map_err(|_| invalid())?
            };
            modifier = if sign == b'-' { -value } else { value };
        }
        let base = roll_dice(vm, dice as f32, sides as f32);
        Ok(base + modifier as f32)
    } else {
        let sides: i64 = if text.is_empty() {
            0
        } else {
            text.parse::<i64>().map_err(|_| invalid())?
        };
        Ok(roll_dice(vm, 1.0, sides as f32))
    }
}

fn hexv(c: u8) -> i32 {
    match c {
        b'0'..=b'9' => (c - b'0') as i32,
        b'a'..=b'f' => (c - b'a') as i32 + 10,
        b'A'..=b'F' => (c - b'A') as i32 + 10,
        _ => -1,
    }
}

/// Percent-decode with `+` as space, as BYOND reads params text. An invalid
/// `%` escape passes through literally, like the stock client's reader.
pub(crate) fn params_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() && hexv(bytes[i + 1]) >= 0 && hexv(bytes[i + 2]) >= 0 => {
                out.push((hexv(bytes[i + 1]) * 16 + hexv(bytes[i + 2])) as u8);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn format_sigfigs(x: f32, digits: f32) -> String {
    let v = f64::from(x);
    if v.is_nan() {
        // dd.exe prints through the MSVC runtime: the default NaN that x86 arithmetic
        // produces (sign bit set, as from inf - inf) is "-nan(ind)".
        return if v.is_sign_negative() { "-nan(ind)" } else { "nan" }.to_string();
    }
    if v.is_infinite() {
        return if v < 0.0 { "-inf".to_string() } else { "inf".to_string() };
    }
    if v == 0.0 {
        return "0".to_string();
    }
    let mut p = digits.trunc();
    if !p.is_finite() {
        p = 0.0;
    }
    let p = p.clamp(0.0, 100.0) as usize;
    let p = p.max(1);
    // C's `%g`: the exponent is the one of the value rounded to p digits, so 999999.7
    // at 6 digits is "1e+06" and 0.0001 stays fixed. Ties round to even, as in dd.exe.
    let raw = format!("{:.*e}", p - 1, v.abs());
    let exp: i32 = raw.split_once('e').and_then(|(_, e)| e.parse().ok()).unwrap_or(0);
    if exp < -4 || exp >= p as i32 {
        let (mantissa, exponent) = raw.split_once('e').unwrap_or((raw.as_str(), "0"));
        let mut mantissa = mantissa.to_string();
        if mantissa.contains('.') {
            while mantissa.ends_with('0') {
                mantissa.pop();
            }
            if mantissa.ends_with('.') {
                mantissa.pop();
            }
        }
        let e: i32 = exponent.parse().unwrap_or(0);
        let sign = if v < 0.0 { "-" } else { "" };
        let esign = if e < 0 { '-' } else { '+' };
        format!("{}{}e{}{:02}", sign, mantissa, esign, e.abs())
    } else {
        let decimals = (p as i32 - 1 - exp).max(0) as usize;
        let mut out = format!("{:.*}", decimals, v);
        if out.contains('.') {
            while out.ends_with('0') {
                out.pop();
            }
            if out.ends_with('.') {
                out.pop();
            }
        }
        out
    }
}



fn civil_from_days(days_since_1970: i64) -> (i64, u32, u32) {
    let z = days_since_1970 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// 2000-01-01 00:00:00 UTC as a Unix timestamp.
const BYOND_EPOCH_UNIX_SECS: f64 = 946_684_800.0;

/// The machine's current UTC offset, in hours.
#[cfg(windows)]
pub(crate) fn local_utc_offset_hours() -> f64 {
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: [u16; 8],
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: [u16; 8],
        daylight_bias: i32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTimeZoneInformation(info: *mut TimeZoneInformation) -> u32;
    }
    // SAFETY: an all-zero TIME_ZONE_INFORMATION is valid, and the call only writes it.
    let mut info: TimeZoneInformation = unsafe { std::mem::zeroed() };
    let id = unsafe { GetTimeZoneInformation(&mut info) };
    let extra = match id {
        1 => info.standard_bias,
        2 => info.daylight_bias,
        _ => 0,
    };
    if id == u32::MAX { 0.0 } else { -f64::from(info.bias + extra) / 60.0 }
}

#[cfg(not(windows))]
pub(crate) fn local_utc_offset_hours() -> f64 {
    0.0
}

fn format_time_text(fmt: Option<&str>, t: Val, tz: Option<f32>) -> String {
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June",
        "July", "August", "September", "October", "November", "December",
    ];
    const MONTHS_SHORT: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun",
        "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const WEEKDAYS_FULL: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    // dd.exe shows local time unless a timezone is given.
    let tz_hours = tz.map_or_else(local_utc_offset_hours, f64::from);
    let stamp = t.as_f32() as f64;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    // BYOND timestamps count deciseconds from 2000-01-01 00:00 UTC. dd.exe (probe
    // `worldfix`): a non-number or a value below 10 is the current time; a value
    // below one week is an offset from today's UTC midnight (so 36000 is 01:00
    // UTC today, then shown in the zone like any other time).
    let unix = if t.tag != 0x2a || !stamp.is_finite() || stamp < 10.0 {
        now
    } else if stamp < 6_048_000.0 {
        (now / 86400.0).floor() * 86400.0 + stamp / 10.0
    } else {
        stamp / 10.0 + BYOND_EPOCH_UNIX_SECS
    };
    let adjusted = unix + tz_hours * 3600.0;
    let whole_days = (adjusted / 86400.0).floor();
    let (days, sod) = (whole_days as i64, adjusted - whole_days * 86400.0);
    let mut days = days;
    let mut sod = sod;
    if sod < 0.0 {
        sod += 86400.0;
        days -= 1;
    }
    let (year, month, day) = civil_from_days(days);
    let hour = (sod / 3600.0) as u32;
    let minute = ((sod % 3600.0) / 60.0) as u32;
    let second = (sod % 60.0) as u32;
    let weekday = WEEKDAYS[(days + 4).rem_euclid(7) as usize];
    let weekday_full = WEEKDAYS_FULL[(days + 4).rem_euclid(7) as usize];
    let month_name = MONTHS[(month - 1) as usize];
    let month_short = MONTHS_SHORT[(month - 1) as usize];
    let format = fmt.unwrap_or("DDD MMM DD hh:mm:ss YYYY");
    render_time_format(format, year, month, day, hour, minute, second, [weekday, weekday_full], month_name, month_short)
}

#[allow(clippy::too_many_arguments)]
fn render_time_format(
    format: &str,
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    [weekday, weekday_full]: [&str; 2],
    month_name: &str,
    month_short: &str,
) -> String {
    // "Day" is the full weekday name; "DAY" and "day" are not tokens (dd.exe).
    let tokens: [(&str, String); 11] = [
        ("YYYY", format!("{:04}", year)),
        ("Day", weekday_full.to_string()),
        ("Month", month_name.to_string()),
        ("MMM", month_short.to_string()),
        ("MM", format!("{:02}", month)),
        ("DDD", weekday.to_string()),
        ("DD", format!("{:02}", day)),
        ("YY", format!("{:02}", year.rem_euclid(100))),
        ("hh", format!("{:02}", hour)),
        ("mm", format!("{:02}", minute)),
        ("ss", format!("{:02}", second)),
    ];
    let mut out = String::new();
    let bytes = format.as_bytes();
    let mut i = 0usize;
    'outer: while i < bytes.len() {
        for (tok, value) in tokens.iter() {
            if tok.is_empty() {
                continue;
            }
            if bytes[i..].starts_with(tok.as_bytes()) {
                out.push_str(value);
                i += tok.len();
                continue 'outer;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}


/// `T[i] = x` on text (dd.exe): a number index can't be written, anything else is no index.
fn text_index_write_error(index: Val) -> &'static str {
    if index.tag == 0x2A { "cannot write to indexed value in this type of list" } else { "bad index" }
}


/// Built-in datum classes whose instances report `parent_type` /datum (dd.exe,
/// tests/probes_diff/generator T26).
const ROOT_PARENTED_DATUMS: &[&str] =
    &["/generator", "/particles", "/sound", "/regex", "/database", "/exception", "/image"];

/// Number of ticks a positive `sleep`/`spawn` delay occupies. The delay is
/// converted to tick units and truncated toward zero, with a one-tick floor:
/// a delay just over one tick still wakes on the next tick. Rounding up here
/// keeps TG's decaying fractional `Master.sleep_delta` on a two-tick cadence.
fn wake_ticks_for_delay(delay: f32, tick_lag: f32) -> u64 {
    if delay <= 0.0 {
        return 0;
    }
    trunc_to_i32(delay / tick_lag).max(1) as u64
}

/// Convert a float to an `i32`-sized integer by truncating toward zero. Values
/// outside the range clamp to its ends; NaN and very negative values give the
/// negative end. Exactly 2^31 wraps to the negative end, as an x86 C cast does.
fn trunc_to_i32(f: f32) -> i64 {
    if 2.1474836e9_f32 < f {
        i64::from(i32::MAX)
    } else if -2.1474836e9_f32 <= f {
        // C's (int) conversion of exactly 2^31 wraps to INT_MIN on x86; Rust's
        // `as i32` would saturate to INT_MAX instead.
        if f == 2_147_483_648.0 { i64::from(i32::MIN) } else { f as i32 as i64 }
    } else {
        -i64::from(i32::MAX)
    }
}

fn push_vector(vm: &Vm<'_>, dim: u8, coords: [f32; 3]) -> Val {
    let mut vecs = vm.world.vectors.borrow_mut();
    let id = vecs.len() as u32;
    vecs.push(Vector { dim, x: coords[0], y: coords[1], z: coords[2] });
    Val { tag: VEC_TAG, data: id }
}

fn vector_of(vm: &Vm<'_>, v: Val) -> Option<Vector> {
    if v.tag != VEC_TAG {
        return None;
    }
    vm.world.vectors.borrow().get(v.data as usize).copied()
}

