//! Byondapi: `call_ext(lib, "byond:fn")(...)` and `"byond,await:fn"`, plus the
//! `Byond_*` / `ByondValue_*` exports libraries call back into.
//!
//! A byondapi library imports those functions from `byondcore.dll`: C/C++ libraries
//! through byondapi.lib's import table, Rust libraries (byondapi-rs, meowtonin) by
//! `GetModuleHandle("byondcore.dll")` plus `GetProcAddress`. Either way a module whose
//! base name is `byondcore.dll` has to be loaded and export the 54 names in
//! byondapi.h (516.1667). [`shim`] writes such a DLL: each export is a 6-byte
//! `jmp [rip+slot]` into a writable table, which rustyond fills with the functions in
//! this file before the first library loads. Nothing in the shim runs on its own.
//!
//! Behaviour follows dd.exe 516.1667 as measured by tests/probes_diff/byondapi (the
//! same test library, built 32-bit for dd.exe and 64-bit for rustyond):
//!
//! - Values cross as BYOND's own `(type, ref)` pairs: rustyond's instance tag 0x29
//!   becomes turf 0x01 / obj 0x02 / mob 0x03 / area 0x04 / client 0x05 / image 0x0D /
//!   datum 0x21, and its list tag 0x28 becomes 0x0F. Refs are rustyond's ids.
//! - A failing call made during `call_ext()` returns false, and `Byond_LastError()`
//!   gives either a plain message ("bad list", "not an atom") or, for a DM runtime
//!   error, the exception as dd.exe prints it: the first 30 characters of the message,
//!   "..." if cut, and " (/exception)". When no `try` is open in the calling proc, a
//!   runtime error also kills the calling proc with that error. dd.exe does that at
//!   once, unwinding through the library; rustyond cannot unwind through foreign
//!   frames, so it lets the function run on to its return (every later Byondapi call in
//!   it fails without effect, but its own non-API side effects still happen, which in
//!   dd.exe they would not), discards its result and raises the error at the
//!   call_ext() site (`[rustyond]` difference, docs/RUNTIME-STATUS.md).
//! - `Byond_CRASH()` raises its message at the call_ext() site, the same deferred way;
//!   a `try` around the call catches it.
//! - Proc calls through the API are waitfor=0: a callee that sleeps returns its `.`.
//!   An error inside the callee is reported there; an unknown proc is reported in the
//!   caller (not inside a `try`) and gives null.
//! - Calls from other threads block until the VM thread runs them, between ticks
//!   (`pump`, at the start of every scheduler drain). Temporary references end with
//!   the tick (`end_tick`). Calls made on the VM thread outside any call_ext() (from a
//!   library callback, say) run at once with persistent references.
//! - Await: the proc sleeps until `Byond_Return()`, which may come from any thread, and
//!   resumes with that value (tests/probes_diff/byondapi t37-t40). In dd.exe 516.1667
//!   the first proc return after the resume returns one level too many: the returning
//!   proc's caller ends at once with its own `.`. rustyond does the same
//!   ([`EXTRA_RETURN_MARK`]).

use super::state::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::thread::ThreadId;

/// byondapi.h `CByondValue`: a 1-byte type, padding and a 4-byte ref or float.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CByondValue {
    pub(crate) ty: u8,
    pub(crate) junk: [u8; 3],
    pub(crate) data: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct CByondXYZ {
    x: i16,
    y: i16,
    z: i16,
    junk: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct CByondPixLoc {
    x: f32,
    y: f32,
    z: i16,
    junk: i16,
}

const C_NULL: CByondValue = CByondValue { ty: 0, junk: [0; 3], data: 0 };
/// byondapi.h `NONE`: a missing string id.
const NONE: u32 = 0xFFFF;
/// The type dd.exe gives the `waiting_proc` argument of an await function (/callee).
const CALLEE_TYPE: u8 = 0x58;
/// Marks a frame parked on an await: the top of its saved stack. Never a DM value.
const AWAIT_MARK: u8 = 0xFD;

/// What call_ext() does next after a Byondapi call.
pub(crate) enum ApiCall {
    Value(Val),
    /// The proc sleeps until `Byond_Return()` for this await id.
    Await(u32),
    Wait(crate::engine::jobs::JobHandle), // vc: bridge
}

enum ApiError {
    /// A DM runtime error (an /exception in dd.exe).
    Runtime(String),
    /// An error of the API itself: false and this message, nothing else.
    Plain(String),
}

/// The VM servicing Byondapi calls on its thread, innermost last.
#[derive(Clone)]
struct Ctx {
    vm: *const Vm<'static>,
    frame: *const Frame,
    /// The proc that ran call_ext(), when this context is a call_ext().
    caller_proc: Option<usize>,
    depth: usize,
    in_try: bool,
    /// References made now are persistent (another thread, or Byond_ThreadSync).
    persistent: bool,
    /// The call_ext() arguments (they hold references).
    args: Vec<Val>,
    /// A runtime error waiting to be raised at the call_ext() site.
    abort: Option<String>,
}

struct AwaitSlot {
    result: Option<Val>,
    parked: bool,
}

thread_local! {
    static CTX: RefCell<Vec<Ctx>> = const { RefCell::new(Vec::new()) };
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
    /// The next proc call is waitfor=0 (consumed by `call_as`).
    static NOWAIT: Cell<bool> = const { Cell::new(false) };
    static AWAITS: RefCell<HashMap<u32, AwaitSlot>> = RefCell::new(HashMap::new());
    static NEXT_AWAIT: Cell<u32> = const { Cell::new(1) };
    /// Byondapi references, keyed by (tag, data) of the rustyond value.
    static PERSISTENT: RefCell<HashMap<(u8, u32), u32>> = RefCell::new(HashMap::new());
    static TEMPORARY: RefCell<HashMap<(u8, u32), u32>> = RefCell::new(HashMap::new());
    /// An await just resumed and no proc has returned since (see [`EXTRA_RETURN_MARK`]).
    static EXTRA_RETURN: Cell<bool> = const { Cell::new(false) };
    /// The VM that last ran a Byondapi call on this thread, for calls made outside one.
    static VM: Cell<*const Vm<'static>> = const { Cell::new(std::ptr::null()) };
}

/// The error a proc's exec returns when it must end because its callee was the first
/// proc to return after an await resumed. dd.exe 516.1667 returns one level too many
/// there: the caller ends with its own `.` (tests/probes_diff/byondapi t37-t40). The
/// caller's call site (`call_as`, `resume_chain`) turns it back into that value; no
/// `try` catches it. Never DM text (starts with NUL).
pub(crate) const EXTRA_RETURN_MARK: &str = "\u{0}byondapi: extra return after await";

/// Consumed by a proc return: whether it also ends the caller.
pub(crate) fn take_extra_return() -> bool {
    EXTRA_RETURN.with(|e| e.replace(false))
}

pub(crate) fn is_extra_return(e: &str) -> bool {
    e == EXTRA_RETURN_MARK
}

/// Set once the world stops: later calls from other threads fail at once, and the ones
/// still queued are dropped, which wakes their threads with an error.
static ENDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn end_world() {
    let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
    ENDED.store(true, std::sync::atomic::Ordering::SeqCst);
    jobs.clear();
}

/// Queue a job for the VM thread; after the world ends it is dropped at once (its
/// sender with it, so a waiting thread wakes with an error).
fn queue(job: Job) {
    let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
    if !ENDED.load(std::sync::atomic::Ordering::SeqCst) {
        jobs.push(job);
    }
}

/// Every value a native Byondapi caller still holds. These are reported by
/// `Byond_Refcount` but deliberately excluded from the VM's own `refcount()`;
/// `native_root_holds` uses them to keep a candidate from being collapsed.
pub(crate) fn for_each_native_value(mut visit: impl FnMut(Val)) {
    let _ = CTX.try_with(|contexts| {
        if let Ok(contexts) = contexts.try_borrow() {
            for cx in contexts.iter() {
                for &value in &cx.args {
                    visit(value);
                }
            }
        }
    });
    let _ = AWAITS.try_with(|awaits| {
        if let Ok(awaits) = awaits.try_borrow() {
            for slot in awaits.values() {
                if let Some(value) = slot.result {
                    visit(value);
                }
            }
        }
    });
    let mut visit_table = |table: &'static std::thread::LocalKey<RefCell<HashMap<(u8, u32), u32>>>| {
        let _ = table.try_with(|held| {
            if let Ok(held) = held.try_borrow() {
                for (&(tag, data), &count) in held.iter() {
                    let value = Val { tag, data };
                    for _ in 0..count {
                        visit(value);
                    }
                }
            }
        });
    };
    visit_table(&PERSISTENT);
    visit_table(&TEMPORARY);
}

/// Once per tick: the references handed out during it on the VM thread end.
pub(crate) fn end_tick() {
    TEMPORARY.with(|t| {
        let mut held = t.borrow_mut();
        for (&(tag, data), &count) in held.iter() {
            for _ in 0..count {
                crate::runtime::refcount::candidate(Val { tag, data });
            }
        }
        held.clear();
    });
}

/// Before any native library loads (either call_ext interface): a library may import
/// byondcore.dll, so the generated one must already be loaded.
pub(crate) fn prepare_loader() {
    let _ = MAIN_THREAD.set(std::thread::current().id());
    if let Err(e) = shim::ensure() {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| eprintln!("{e}"));
    }
}

static MAIN_THREAD: OnceLock<ThreadId> = OnceLock::new();
static DMB_VERSION: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

type Job = Box<dyn FnOnce(&Vm) + Send>;
static JOBS: Mutex<Vec<Job>> = Mutex::new(Vec::new());

pub(crate) fn set_dmb_version(version: u32) {
    DMB_VERSION.store(version, std::sync::atomic::Ordering::Relaxed);
}

/// A tick of dd.exe takes wall time, so a library thread that will `Byond_Return`
/// or queue a call has had time to run before the next tick. Headless tick loops
/// that advance instantly (`--exec-seq`) call this between ticks: while a proc is
/// parked on an await with no result yet and no thread job is queued, wait up to
/// `limit` for one to arrive. Returns at once when nothing is awaited.
pub(crate) fn wait_for_await_progress(limit: std::time::Duration) {
    let waiting = || AWAITS.with(|a| a.borrow().values().any(|s| s.parked && s.result.is_none()));
    let queued = || !JOBS.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
    let end = std::time::Instant::now() + limit;
    while waiting() && !queued() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Consumed by `call_as`: whether this proc call is a Byondapi (waitfor=0) call.
pub(crate) fn take_nowait() -> bool {
    NOWAIT.with(|n| n.replace(false))
}

/// `byond:` or `byond,await:` (each optionally with `@`, stdcall on 32-bit BYOND).
/// Returns the export name and whether it is the await format.
pub(crate) fn parse_function(function: &str) -> Option<(&str, bool)> {
    let f = function.strip_prefix('@').unwrap_or(function);
    let (rest, wait) = if let Some(rest) = f.strip_prefix("byond:") {
        (rest, false)
    } else if let Some(rest) = f.strip_prefix("byond,await:") {
        (rest, true)
    } else {
        return None;
    };
    Some((rest.strip_prefix('@').unwrap_or(rest), wait))
}

fn set_last_error(msg: &str) {
    let c = CString::new(msg.replace('\0', "")).unwrap_or_default();
    LAST_ERROR.with(|e| *e.borrow_mut() = c);
}

/// dd.exe's text for an exception in Byond_LastError(): `name (/exception)`, the name
/// cut to 30 characters plus "..." (tests/probes_diff/byondapi t6, t7, t10).
fn describe_exception(msg: &str) -> String {
    let msg = msg.trim_end_matches('\n');
    if msg.chars().count() > 30 {
        format!("{}... (/exception)", msg.chars().take(30).collect::<String>())
    } else {
        format!("{msg} (/exception)")
    }
}

fn on_vm_thread() -> bool {
    MAIN_THREAD.get().is_some_and(|id| *id == std::thread::current().id())
}

/// A copy of the innermost context, if the VM is servicing calls on this thread.
fn current() -> Option<Ctx> {
    CTX.with(|c| c.borrow().last().cloned())
}

fn with_top(f: impl FnOnce(&mut Ctx)) {
    CTX.with(|c| {
        if let Some(top) = c.borrow_mut().last_mut() {
            f(top);
        }
    });
}

/// Run `op` on the VM thread: right here when this is it, otherwise queued for the
/// next `pump` while this thread blocks. `None` means it failed; Byond_LastError()
/// has the reason on the calling thread.
fn api<R: Send + 'static>(op: impl FnOnce(&Vm, &Ctx) -> Result<R, ApiError> + Send + 'static) -> Option<R> {
    if on_vm_thread() {
        let Some(cx) = current() else {
            // Outside any call_ext() (a library callback, say): run now with a fresh
            // context whose references are persistent, as a ThreadSync callback's are.
            let vm = VM.with(Cell::get);
            if vm.is_null() {
                set_last_error("no world is running Byondapi calls now");
                return None;
            }
            // SAFETY: VM is set by the VM itself and lives for the whole run.
            let vm = unsafe { &*vm };
            let frame = vm.standalone_frame(Val::null(), 0);
            CTX.with(|c| c.borrow_mut().push(Ctx {
                vm: vm as *const Vm<'static>,
                frame: &frame as *const Frame,
                caller_proc: None,
                depth: 0,
                in_try: false,
                persistent: true,
                args: Vec::new(),
                abort: None,
            }));
            let out = api(op);
            CTX.with(|c| c.borrow_mut().pop());
            vm.suspended.set(false);
            return out;
        };
        if let Some(msg) = &cx.abort {
            set_last_error(&describe_exception(msg));
            return None;
        }
        // SAFETY: the context's VM outlives every context pushed for it.
        let vm = unsafe { &*cx.vm };
        // A panic must not cross the extern "C" boundary (that aborts the process).
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(vm, &cx)))
            .unwrap_or_else(|_| Err(ApiError::Plain("[rustyond] internal error in a Byondapi call".into())));
        return match out {
            Ok(r) => Some(r),
            Err(ApiError::Plain(msg)) => {
                set_last_error(&msg);
                None
            }
            Err(ApiError::Runtime(msg)) => {
                set_last_error(&describe_exception(&msg));
                if cx.caller_proc.is_some() && !cx.in_try {
                    with_top(|top| top.abort = Some(msg));
                }
                None
            }
        };
    }
    if MAIN_THREAD.get().is_none() || ENDED.load(std::sync::atomic::Ordering::SeqCst) {
        set_last_error("no world is running");
        return None;
    }
    let (tx, rx) = mpsc::channel::<Result<R, String>>();
    let job: Job = Box::new(move |vm: &Vm| {
        let cx = current().expect("pump pushes a context");
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(vm, &cx)))
            .unwrap_or_else(|_| Err(ApiError::Plain("[rustyond] internal error in a Byondapi call".into())));
        let out = match out {
            Ok(r) => Ok(r),
            Err(ApiError::Plain(msg)) => Err(msg),
            Err(ApiError::Runtime(msg)) => Err(describe_exception(&msg)),
        };
        let _ = tx.send(out);
    });
    queue(job);
    match rx.recv() {
        Ok(Ok(r)) => Some(r),
        Ok(Err(msg)) => {
            set_last_error(&msg);
            None
        }
        Err(_) => {
            set_last_error("the world shut down before the call ran");
            None
        }
    }
}

fn key(v: Val) -> (u8, u32) {
    (v.tag, v.data)
}

impl<'a> Vm<'a> {
    fn refcounted(&self, v: Val) -> bool {
        match v.tag {
            0x28 => v.data != u32::MAX,
            0x29 => self.objects.borrow().get(v.data as usize).is_some_and(|slot| {
                slot.class_id != DELETED_CLASS && self.class_tags_rc.get(slot.class_id as usize) != Some(&0x0A)
            }),
            _ => false,
        }
    }

    /// A reference handed to the library: temporary on the VM thread inside a call,
    /// persistent from other threads and Byond_ThreadSync.
    fn note_ref(&self, cx: &Ctx, v: Val) {
        if !self.refcounted(v) {
            return;
        }
        let table = if cx.persistent { &PERSISTENT } else { &TEMPORARY };
        table.with(|t| *t.borrow_mut().entry(key(v)).or_insert(0) += 1);
    }

    fn to_c(&self, v: Val) -> CByondValue {
        let ty = match v.tag {
            0x29 => self.instance_type_id(v.data),
            0x28 => 0x0F,
            t => t,
        };
        CByondValue { ty, junk: [0; 3], data: v.data }
    }

    fn standalone(&self, cx: &Ctx) -> Frame {
        let mut f = self.standalone_frame(Val::null(), cx.depth);
        // SAFETY: a context's frame outlives the context.
        f.usr = unsafe { &*cx.frame }.usr;
        f
    }

    /// Run `words` on a fresh frame with `stack` as its operand stack: how the API
    /// reuses the VM's own semantics for new, length, locate, block and friends.
    /// A New() that sleeps returns the new object right away (waitfor=0).
    fn run_ops(&self, cx: &Ctx, stack: Vec<Val>, words: &[u32]) -> Result<Val, String> {
        let mut f = self.standalone(cx);
        let mut stack: Vec<Val> = stack.into_iter().map(|v| self.live(v)).collect();
        let out = self.exec(words, &mut f, cx.depth + 1, &mut stack, 0);
        let slept = self.suspended.replace(false);
        match out? {
            Outcome::Done(v) => Ok(v),
            Outcome::Yielded => {
                let _ = slept;
                // This frame is the outermost one of the queued task; take it off
                // and keep the value it would have produced.
                let mut pending = self.pending.borrow_mut();
                let cont = pending.last_frames_mut().and_then(|frames| frames.pop());
                Ok(match cont.map(|c| c.action) {
                    Some(ResumeAction::PushConst(v)) => v,
                    _ => Val::null(),
                })
            }
        }
    }

    fn find_string_id(&self, s: &str) -> Option<u32> {
        {
            let mut map = self.intern.borrow_mut();
            if map.is_empty() {
                for (i, t) in self.strings.iter().enumerate() {
                    map.entry(t.clone()).or_insert(i as u32);
                }
            }
            if let Some(&id) = map.get(s) {
                return Some(id);
            }
        }
        None
    }

    /// Byond_ToString: dd.exe prints integers up to 2^24 in full (1e7 is "10000000")
    /// and other numbers with 6 significant digits (123456789 is "1.23457e+08",
    /// tests/probes_diff/byondapi t4/t35); everything else as DM text.
    fn api_text(&self, v: Val) -> String {
        if v.tag == 0x2A {
            let x = v.as_f32();
            if x.fract() == 0.0 && x.abs() <= 16_777_216.0 {
                return format!("{}", x as i64);
            }
            return super::execute::format_sigfigs(x, 6.0);
        }
        if v == WORLD {
            return String::new();
        }
        self.render_val(&v)
    }

    fn class_path_of(&self, id: u32) -> Option<String> {
        let class = self.objects.borrow().get(id as usize)?.class_id;
        self.class_paths.get(class as usize).cloned()
    }

    /// Whether `name` is a var of `loc` (dd.exe raises "undefined variable" otherwise).
    fn has_var(&self, f: &Frame, loc: Val, name: u32) -> bool {
        match loc.tag {
            0x29 => {
                let objects = self.objects.borrow();
                let Some(slot) = objects.get(loc.data as usize) else { return false };
                if slot.fields.get(&name).is_some() {
                    return true;
                }
                let class = slot.class_id as usize;
                drop(objects);
                vars_known(f, class, name)
            }
            0x0E => {
                f.world_var_ids.contains(&name)
                    || self.world.dynamic_fields.borrow().contains_key(&name)
            }
            _ => true,
        }
    }

    /// A value as dd.exe names it in these errors: text quoted with its quotes
    /// escaped (`Cannot read "text".len` reads `Cannot read \"text\".len`, t6).
    fn describe_in_error(&self, f: &Frame, v: Val) -> String {
        if v.tag == 0x06 {
            return format!("\\\"{}\\\"", self.string_of(v.data).replace('"', "\\\""));
        }
        self.describe_arg(f, v)
    }

    fn api_read_var(&self, cx: &Ctx, loc: Val, name: &str) -> Result<Val, ApiError> {
        let loc = self.live(loc);
        let f = self.standalone(cx);
        if matches!(loc.tag, 0x00 | 0x06 | 0x2A) {
            return Err(ApiError::Runtime(format!("Cannot read {}.{name}", self.describe_in_error(&f, loc))));
        }
        let id = self.alloc_string(name.to_owned());
        if !self.has_var(&f, loc, id) {
            return Err(ApiError::Runtime(self.undefined_var(loc, name, false)));
        }
        f.set_cache(loc);
        let v = self.read_var(&f, &Var::Field(id)).map_err(ApiError::Runtime)?;
        self.note_ref(cx, v);
        Ok(v)
    }

    fn undefined_var(&self, loc: Val, name: &str, write: bool) -> String {
        let owner = if loc == WORLD {
            "world".to_owned()
        } else {
            self.class_path_of(loc.data).unwrap_or_default()
        };
        let word = if write { "Undefined" } else { "undefined" };
        format!("{word} variable {owner}/var/{name}")
    }

    fn api_write_var(&self, cx: &Ctx, loc: Val, name: &str, val: Val) -> Result<(), ApiError> {
        let (loc, val) = (self.live(loc), self.live(val));
        let mut f = self.standalone(cx);
        if matches!(loc.tag, 0x00 | 0x06 | 0x2A) {
            return Err(ApiError::Runtime(format!("Cannot modify {}.{name}.", self.describe_in_error(&f, loc))));
        }
        let id = self.alloc_string(name.to_owned());
        if !self.has_var(&f, loc, id) {
            return Err(ApiError::Runtime(self.undefined_var(loc, name, true)));
        }
        f.set_cache(loc);
        self.assign(&mut f, Var::Field(id), val, cx.depth + 1).map_err(ApiError::Runtime)
    }

    /// A proc call through the API: waitfor=0. Errors inside the callee are reported
    /// there; a failing call itself (unknown proc) is reported in the calling proc
    /// unless a `try` is open there, and gives null.
    fn api_call_result(&self, cx: &Ctx, out: Result<Val, String>) -> Val {
        NOWAIT.with(|n| n.set(false));
        self.suspended.set(false);
        match out {
            Ok(v) => {
                self.note_ref(cx, v);
                v
            }
            Err(e) => {
                if let (Some(proc), false) = (cx.caller_proc, cx.in_try) {
                    // SAFETY: a context's frame outlives the context.
                    self.report_frame_error(proc, unsafe { &*cx.frame }, &e);
                }
                Val::null()
            }
        }
    }

    fn api_call_proc(&self, cx: &Ctx, src: Val, name: &str, args: Vec<Val>) -> Val {
        let src = self.live(src);
        let args = args.into_iter().map(|v| self.live(v)).collect();
        let f = self.standalone(cx);
        let id = self.alloc_string(name.to_owned());
        NOWAIT.with(|n| n.set(true));
        let out = self.invoke(Var::DynamicProc(id), args, &f, cx.depth + 1, None, Some(src));
        self.api_call_result(cx, out)
    }

    fn api_call_global(&self, cx: &Ctx, name: &str, args: Vec<Val>) -> Val {
        // dd.exe looks the name up as /proc/<name>: "/proc/gadd" finds nothing (t9).
        let Some(&idx) = self.proc_index.get(&format!("/proc/{name}")) else { return Val::null() };
        // SAFETY: a context's frame outlives the context.
        let usr = unsafe { &*cx.frame }.usr;
        NOWAIT.with(|n| n.set(true));
        let out = self.call_as(idx, args, cx.depth + 1, Val::null(), usr);
        self.api_call_result(cx, out)
    }

    fn api_new(&self, cx: &Ctx, ty: Val, args: Vec<Val>) -> Result<Val, ApiError> {
        let ty = if ty.tag == 0x06 {
            let path = self.run_ops(cx, vec![ty], &[0x10a, 0x12]).map_err(ApiError::Runtime)?;
            if path.tag == 0 {
                return Err(ApiError::Runtime(format!("Cannot create objects of type {}.", self.string_of(ty.data))));
            }
            path
        } else {
            ty
        };
        let argc = args.len() as u32;
        let mut stack = vec![ty];
        stack.extend(args);
        let v = self.run_ops(cx, stack, &[0x01, argc, 0x12]).map_err(ApiError::Runtime)?;
        self.note_ref(cx, v);
        Ok(v)
    }

    fn list_id(&self, v: Val) -> Result<u32, ApiError> {
        let v = self.live(v);
        if v.tag == 0x28 { Ok(v.data) } else { Err(ApiError::Plain("bad list".into())) }
    }

    fn api_read_list(&self, cx: &Ctx, list: Val, assoc: bool) -> Result<Vec<Val>, ApiError> {
        let id = self.list_id(list)?;
        let f = self.standalone(cx);
        let items = f.list_items(id);
        let out = if assoc {
            let lists = f.lists();
            items.iter().flat_map(|&k| [k, lists.get(id, k).unwrap_or_else(Val::null)]).collect()
        } else {
            items
        };
        for v in &out {
            self.note_ref(cx, *v);
        }
        Ok(out)
    }

    fn api_list_index(&self, cx: &Ctx, list: Val, idx: Val, write: Option<Val>) -> Result<Val, ApiError> {
        self.list_id(list)?;
        let mut f = self.standalone(cx);
        f.set_cache(list);
        f.cache_key.set(idx);
        match write {
            None => {
                let v = self.read_var(&f, &Var::CacheIndex).map_err(ApiError::Runtime)?;
                self.note_ref(cx, v);
                Ok(v)
            }
            Some(val) => {
                let val = self.live(val);
                self.assign(&mut f, Var::CacheIndex, val, cx.depth + 1).map_err(ApiError::Runtime)?;
                Ok(Val::null())
            }
        }
    }

    /// Byond_PixLoc / Byond_BoundPixLoc: 1-based pixel coordinates; an atom off the
    /// map is (0,0,0) (t22). `dir` None is the atom's own pixloc.
    fn api_pixloc(&self, cx: &Ctx, atom: Val, dir: Option<u8>) -> Result<CByondPixLoc, ApiError> {
        let atom = self.live(atom);
        let f = self.standalone(cx);
        if atom.tag != 0x29 || !matches!(object_tag(&f, atom.data), 0x08..=0x0B) {
            return Err(ApiError::Plain("not an atom".into()));
        }
        let Some((b, z)) = self.pixel_box(&f, atom) else { return Ok(CByondPixLoc::default()) };
        let (x, y) = match dir {
            None => {
                let var = |name: &str| self.field_by_name(atom, name).filter(|v| v.tag == 0x2A).map_or(0.0, |v| v.as_f32());
                let is_turf = object_tag(&f, atom.data) == 0x0A;
                let (bx, by) = if is_turf { (0.0, 0.0) } else { (var("bound_x"), var("bound_y")) };
                (b.x0 as f32 - bx + 1.0, b.y0 as f32 - by + 1.0)
            }
            Some(d) => {
                let x = if d & 4 != 0 {
                    b.x1 as f32
                } else if d & 8 != 0 {
                    b.x0 as f32
                } else {
                    (b.x0 + b.x1) as f32 / 2.0
                };
                let y = if d & 1 != 0 {
                    b.y1 as f32
                } else if d & 2 != 0 {
                    b.y0 as f32
                } else {
                    (b.y0 + b.y1) as f32 / 2.0
                };
                (x + 1.0, y + 1.0)
            }
        };
        Ok(CByondPixLoc { x, y, z: z as i16, junk: 0 })
    }

    /// A reference the library passed in, as the VM sees it: one to a deleted or
    /// never-made object or list is null, as in dd.exe ("Cannot read null.foo", "bad
    /// list"; tests/probes_diff/byondapi t41).
    fn live(&self, v: Val) -> Val {
        if self.api_test_ref(v) { v } else { Val::null() }
    }

    fn api_test_ref(&self, v: Val) -> bool {
        match v.tag {
            0x29 => self.objects.borrow().get(v.data as usize).is_some_and(|s| s.class_id != DELETED_CLASS),
            0x28 => v.data == u32::MAX || (v.data as usize) < self.dmlists.borrow().len(),
            _ => true,
        }
    }

    fn api_refcount(&self, cx: &Ctx, v: Val) -> u32 {
        let v = self.live(v);
        if !self.refcounted(v) {
            return 0;
        }
        // SAFETY: a context's frame outlives the context.
        let f = unsafe { &*cx.frame };
        let held = |t: &'static std::thread::LocalKey<RefCell<HashMap<(u8, u32), u32>>>| {
            t.with(|t| t.borrow().get(&key(v)).copied().unwrap_or(0))
        };
        let args = CTX.with(|c| {
            c.borrow().iter().map(|cx| cx.args.iter().filter(|a| **a == v).count() as u32).sum::<u32>()
        });
        self.refcount(f, &[], Val::null(), v) + args + held(&PERSISTENT) + held(&TEMPORARY)
    }

    /// call_ext(library, "byond:fn")(args), or the await form.
    pub(crate) fn byondapi_call(
        &self,
        f: &Frame,
        depth: usize,
        library: &str,
        function: &str,
        args: Vec<Val>,
    ) -> Result<ApiCall, String> {
        let Some((name, wait)) = parse_function(function) else {
            return Err(format!("not a byondapi function: {function}"));
        };
        let _ = MAIN_THREAD.set(std::thread::current().id());
        VM.with(|v| v.set((self as *const Vm<'a>).cast::<Vm<'static>>()));
        if let Err(e) = shim::ensure() {
            // No Byondapi on this target yet: null and a warning, not a runtime error.
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| eprintln!("{e}"));
            return Ok(ApiCall::Value(Val::null()));
        }
        // dd.exe gives the same text for a missing library and a missing function
        // (tests/probes_diff/byondapi t31, t32). The shimmed libraries (native.rs)
        // give null instead, as through the string interface.
        let symbol = match super::native::resolve(&self.base_dir, library, name) {
            Ok(symbol) => symbol,
            Err(e) => {
                super::native::warn_once(library, function, &e);
                if super::native::shimmed_library(library) {
                    return Ok(ApiCall::Value(Val::null()));
                }
                return Err(super::native::missing_procedure_error());
            }
        };
        let argv: Vec<CByondValue> = args.iter().map(|v| self.to_c(*v)).collect();
        let cx = Ctx {
            // SAFETY: only the lifetime is erased; contexts never outlive this call.
            vm: (self as *const Vm<'a>).cast::<Vm<'static>>(),
            frame: f as *const Frame,
            caller_proc: Some(self.cur_proc.get()),
            depth,
            in_try: self.open_tries.get() > 0,
            persistent: false,
            args,
            abort: None,
        };
        CTX.with(|c| c.borrow_mut().push(cx));
        let ptr = if argv.is_empty() { std::ptr::null() } else { argv.as_ptr() };
        let result = if wait {
            let id = NEXT_AWAIT.with(|n| {
                let id = n.get();
                n.set(id.wrapping_add(1).max(1));
                id
            });
            AWAITS.with(|a| a.borrow_mut().insert(id, AwaitSlot { result: None, parked: false }));
            let waiting = CByondValue { ty: CALLEE_TYPE, junk: [0; 3], data: id };
            type AwaitFn = unsafe extern "C" fn(u32, *const CByondValue, CByondValue);
            // SAFETY: a `byond,await:` export has this signature (byondapi.h).
            let func: AwaitFn = unsafe { std::mem::transmute::<*mut c_void, AwaitFn>(symbol) };
            unsafe { func(argv.len() as u32, ptr, waiting) };
            ApiCall::Await(id)
        } else {
            type SyncFn = unsafe extern "C" fn(u32, *const CByondValue) -> CByondValue;
            // SAFETY: a `byond:` export has this signature (byondapi.h).
            let func: SyncFn = unsafe { std::mem::transmute::<*mut c_void, SyncFn>(symbol) };
            let out = unsafe { func(argv.len() as u32, ptr) };
            ApiCall::Value(from_c(out))
        };
        let cx = CTX.with(|c| c.borrow_mut().pop()).expect("context pushed above");
        for &value in &cx.args {
            crate::runtime::refcount::candidate(value);
        }
        self.suspended.set(false);
        if let Some(msg) = cx.abort {
            if let ApiCall::Await(id) = result
                && let Some(slot) = AWAITS.with(|a| a.borrow_mut().remove(&id))
                && let Some(value) = slot.result
            {
                crate::runtime::refcount::candidate(value);
            }
            return Err(msg);
        }
        Ok(result)
    }

    /// Park the proc that ran an await call. Its frame waits in `pending` (so its
    /// callers can queue behind it) until `pump` sees the Byond_Return value.
    pub(crate) fn byondapi_park(&self, words: &[u32], pc: usize, stack: &[Val], f: &Frame, id: u32) {
        let mut saved = stack.to_vec();
        saved.push(Val { tag: AWAIT_MARK, data: id });
        AWAITS.with(|a| {
            if let Some(slot) = a.borrow_mut().get_mut(&id) {
                slot.parked = true;
            }
        });
        self.pending.borrow_mut().push(TaskState {
            frames: vec![Cont {
                words: words.to_vec(),
                pc,
                stack: saved,
                f: f.clone(),
                proc: self.cur_proc.get(),
                action: ResumeAction::None,
                hook: None,
                stat_cycle: None,
            }],
            wake: u64::MAX,
            winget: None,
            prompt: None,
        });
    }

    /// At each scheduler drain: run calls queued by other threads, and resume procs
    /// whose await has a value.
    pub(crate) fn byondapi_pump(&self) {
        if MAIN_THREAD.get().is_none() {
            return;
        }
        loop {
            let jobs: Vec<Job> = std::mem::take(&mut *JOBS.lock().unwrap_or_else(|e| e.into_inner()));
            if jobs.is_empty() {
                break;
            }
            let frame = self.standalone_frame(Val::null(), 0);
            for job in jobs {
                CTX.with(|c| {
                    c.borrow_mut().push(Ctx {
                        vm: (self as *const Vm<'a>).cast::<Vm<'static>>(),
                        frame: &frame as *const Frame,
                        caller_proc: None,
                        depth: 0,
                        in_try: false,
                        persistent: true,
                        args: Vec::new(),
                        abort: None,
                    })
                });
                job(self);
                if let Some(cx) = CTX.with(|c| c.borrow_mut().pop()) {
                    for &value in &cx.args {
                        crate::runtime::refcount::candidate(value);
                    }
                }
                self.suspended.set(false);
            }
        }
        let ready: Vec<(u32, Val)> = AWAITS.with(|a| {
            a.borrow().iter().filter(|(_, s)| s.parked).filter_map(|(id, s)| s.result.map(|v| (*id, v))).collect()
        });
        for (id, value) in ready {
            if let Some(slot) = AWAITS.with(|a| a.borrow_mut().remove(&id))
                && let Some(held) = slot.result
            {
                crate::runtime::refcount::candidate(held);
            }
            let mark = Val { tag: AWAIT_MARK, data: id };
            let pos = self.pending.borrow().iter().position(|t| {
                t.wake == u64::MAX && t.frames.first().and_then(|c| c.stack.last()) == Some(&mark)
            });
            let Some(pos) = pos else { continue };
            let task = self.pending.borrow_mut().remove(pos);
            let mut frames = task.frames;
            if let Some(cont) = frames.first_mut() {
                cont.stack.pop();
                cont.stack.push(value);
            }
            // The resumed chain runs now, its callers included. The first proc return
            // in it also ends that proc's caller (EXTRA_RETURN_MARK). What dd.exe does
            // when the chain sleeps again before any return is not measured; rustyond
            // drops the extra return there and says so.
            EXTRA_RETURN.with(|e| e.set(true));
            self.resume_chain(frames);
            if EXTRA_RETURN.with(|e| e.replace(false)) {
                let f = self.standalone_frame(Val::null(), 0);
                self.diagnose(
                    &f,
                    "byondapi: an awaiting proc slept again before any proc returned; dd.exe's extra return after an await is not reproduced past that sleep".into(),
                );
            }
        }
    }
}

fn from_c(c: CByondValue) -> Val {
    match c.ty {
        0x01..=0x05 | 0x0D | 0x21 => Val { tag: 0x29, data: c.data },
        0x0F => Val { tag: 0x28, data: c.data },
        t => Val { tag: t, data: c.data },
    }
}

/// Copy a C value the library passed by pointer (null reads as null).
unsafe fn read(p: *const CByondValue) -> Val {
    if p.is_null() { Val::null() } else { from_c(unsafe { *p }) }
}

unsafe fn read_c(p: *const CByondValue) -> CByondValue {
    if p.is_null() { C_NULL } else { unsafe { *p } }
}

unsafe fn text_arg(p: *const c_char) -> String {
    if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

unsafe fn write<T>(p: *mut T, v: T) {
    if !p.is_null() {
        unsafe { *p = v };
    }
}

unsafe fn vals(p: *const CByondValue, n: u32) -> Vec<Val> {
    if p.is_null() || n == 0 {
        return Vec::new();
    }
    unsafe { std::slice::from_raw_parts(p, n as usize) }.iter().map(|c| from_c(*c)).collect()
}

/// Fill a caller-allocated array: true when it fits, else false with the length
/// needed in `*len` (byondapi.h's ReadList/Block convention).
unsafe fn fill(items: Vec<CByondValue>, out: *mut CByondValue, len: *mut u32) -> bool {
    let have = if len.is_null() { 0 } else { unsafe { *len } };
    unsafe { write(len, items.len() as u32) };
    if items.is_empty() {
        return true;
    }
    if out.is_null() || (have as usize) < items.len() {
        return false;
    }
    unsafe { std::ptr::copy_nonoverlapping(items.as_ptr(), out, items.len()) };
    true
}

// ---------------------------------------------------------------------------
// The exports (byondapi.h order).
// ---------------------------------------------------------------------------

unsafe extern "C" fn byond_last_error() -> *const c_char {
    LAST_ERROR.with(|e| e.borrow().as_ptr())
}

unsafe extern "C" fn byond_get_version(version: *mut u32, build: *mut u32) {
    unsafe {
        write(version, 516);
        write(build, 1667);
    }
}

unsafe extern "C" fn byond_get_dmb_version() -> u32 {
    DMB_VERSION.load(std::sync::atomic::Ordering::Relaxed)
}

unsafe extern "C" fn value_clear(v: *mut CByondValue) {
    unsafe { write(v, C_NULL) };
}

unsafe extern "C" fn value_type(v: *const CByondValue) -> u8 {
    unsafe { read_c(v) }.ty
}

unsafe extern "C" fn value_is_null(v: *const CByondValue) -> bool {
    unsafe { read_c(v) }.ty == 0
}

unsafe extern "C" fn value_is_num(v: *const CByondValue) -> bool {
    unsafe { read_c(v) }.ty == 0x2A
}

unsafe extern "C" fn value_is_str(v: *const CByondValue) -> bool {
    unsafe { read_c(v) }.ty == 0x06
}

/// The list-like types of BYOND's own IsList test (user lists and the built-in
/// special lists).
unsafe extern "C" fn value_is_list(v: *const CByondValue) -> bool {
    matches!(unsafe { read_c(v) }.ty, 0x0F..=0x1C | 0x2C..=0x39 | 0x40..=0x44 | 0x46..=0x52 | 0x54 | 0x55)
}

unsafe extern "C" fn value_is_true(v: *const CByondValue) -> bool {
    let c = unsafe { read_c(v) };
    match c.ty {
        0x00 => false,
        0x2A => f32::from_bits(c.data) != 0.0,
        0x06 => api(move |vm, _| Ok(!vm.string_of(c.data).is_empty())).unwrap_or(false),
        _ => true,
    }
}

unsafe extern "C" fn value_get_num(v: *const CByondValue) -> f32 {
    let c = unsafe { read_c(v) };
    if c.ty == 0x2A { f32::from_bits(c.data) } else { 0.0 }
}

unsafe extern "C" fn value_get_ref(v: *const CByondValue) -> u32 {
    let c = unsafe { read_c(v) };
    if matches!(c.ty, 0x00 | 0x2A) { 0 } else { c.data }
}

unsafe extern "C" fn value_set_num(v: *mut CByondValue, f: f32) {
    unsafe { write(v, CByondValue { ty: 0x2A, junk: [0; 3], data: f.to_bits() }) };
}

unsafe extern "C" fn value_set_str(v: *mut CByondValue, s: *const c_char) {
    let text = unsafe { text_arg(s) };
    let out = api(move |vm, cx| {
        let id = vm.alloc_string(text);
        let _ = cx;
        Ok(CByondValue { ty: 0x06, junk: [0; 3], data: id })
    });
    unsafe { write(v, out.unwrap_or(C_NULL)) };
}

unsafe extern "C" fn value_set_str_id(v: *mut CByondValue, id: u32) {
    let id = if id == NONE { 0 } else { id };
    unsafe { write(v, CByondValue { ty: 0x06, junk: [0; 3], data: id }) };
}

unsafe extern "C" fn value_set_ref(v: *mut CByondValue, ty: u8, r: u32) {
    unsafe { write(v, CByondValue { ty, junk: [0; 3], data: r }) };
}

unsafe extern "C" fn value_equals(a: *const CByondValue, b: *const CByondValue) -> bool {
    let (a, b) = unsafe { (read(a), read(b)) };
    val_eq(&a, &b)
}

type Callback = unsafe extern "C" fn(*mut c_void) -> CByondValue;

struct SendPtr(usize, usize);
// SAFETY: the library hands these pointers to its own callback; BYOND calls it on the
// VM thread just as rustyond does.
unsafe impl Send for SendPtr {}

unsafe extern "C" fn byond_thread_sync(cb: Option<Callback>, data: *mut c_void, block: bool) -> CByondValue {
    let Some(cb) = cb else { return C_NULL };
    if on_vm_thread() && current().is_some() {
        // On the VM thread already: run now; its references are persistent.
        let mut cx = current().expect("checked");
        cx.persistent = true;
        CTX.with(|c| c.borrow_mut().push(cx));
        let out = unsafe { cb(data) };
        let inner = CTX.with(|c| c.borrow_mut().pop());
        if let Some(msg) = inner.and_then(|i| i.abort) {
            with_top(|top| top.abort = Some(msg));
        }
        return out;
    }
    let ptrs = SendPtr(cb as usize, data as usize);
    let run = move |_: &Vm, _: &Ctx| {
        let p = ptrs;
        // SAFETY: rebuilt from the pointers the library passed above.
        let cb: Callback = unsafe { std::mem::transmute::<usize, Callback>(p.0) };
        Ok(SendValue(unsafe { cb(p.1 as *mut c_void) }))
    };
    // On the VM thread outside any call_ext() api() runs it now, blocking or not.
    if block || on_vm_thread() {
        api(run).map_or(C_NULL, |v| v.0)
    } else {
        if MAIN_THREAD.get().is_some() {
            let job: Job = Box::new(move |vm: &Vm| {
                let cx = current().expect("pump pushes a context");
                let _ = run(vm, &cx);
            });
            queue(job);
        }
        C_NULL
    }
}

struct SendValue(CByondValue);
// SAFETY: plain data.
unsafe impl Send for SendValue {}

unsafe extern "C" fn byond_get_str_id(s: *const c_char) -> u32 {
    let text = unsafe { text_arg(s) };
    api(move |vm, _| Ok(vm.find_string_id(&text).unwrap_or(NONE))).unwrap_or(NONE)
}

unsafe extern "C" fn byond_add_get_str_id(s: *const c_char) -> u32 {
    let text = unsafe { text_arg(s) };
    api(move |vm, _| Ok(vm.alloc_string(text))).unwrap_or(NONE)
}

unsafe extern "C" fn byond_read_var(loc: *const CByondValue, name: *const c_char, out: *mut CByondValue) -> bool {
    let (loc, name) = unsafe { (read(loc), text_arg(name)) };
    match api(move |vm, cx| vm.api_read_var(cx, loc, &name).map(|v| SendValue(vm.to_c(v)))) {
        Some(v) => {
            unsafe { write(out, v.0) };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn byond_read_var_by_str_id(loc: *const CByondValue, name: u32, out: *mut CByondValue) -> bool {
    let loc = unsafe { read(loc) };
    match api(move |vm, cx| vm.api_read_var(cx, loc, &vm.string_of(name)).map(|v| SendValue(vm.to_c(v)))) {
        Some(v) => {
            unsafe { write(out, v.0) };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn byond_write_var(loc: *const CByondValue, name: *const c_char, val: *const CByondValue) -> bool {
    let (loc, name, val) = unsafe { (read(loc), text_arg(name), read(val)) };
    api(move |vm, cx| vm.api_write_var(cx, loc, &name, val)).is_some()
}

unsafe extern "C" fn byond_write_var_by_str_id(loc: *const CByondValue, name: u32, val: *const CByondValue) -> bool {
    let (loc, val) = unsafe { (read(loc), read(val)) };
    api(move |vm, cx| vm.api_write_var(cx, loc, &vm.string_of(name), val)).is_some()
}

unsafe extern "C" fn byond_create_list(out: *mut CByondValue) -> bool {
    match api(move |vm, cx| {
        let id = vm.standalone(cx).push_list(Vec::new());
        let v = Val { tag: 0x28, data: id };
        vm.note_ref(cx, v);
        Ok(SendValue(vm.to_c(v)))
    }) {
        Some(v) => {
            unsafe { write(out, v.0) };
            true
        }
        None => false,
    }
}

fn read_list_export(loc: *const CByondValue, out: *mut CByondValue, len: *mut u32, assoc: bool) -> bool {
    let loc = unsafe { read(loc) };
    match api(move |vm, cx| {
        vm.api_read_list(cx, loc, assoc).map(|items| items.into_iter().map(|v| SendValue(vm.to_c(v))).collect::<Vec<_>>())
    }) {
        Some(items) => unsafe { fill(items.into_iter().map(|v| v.0).collect(), out, len) },
        None => {
            unsafe { write(len, 0) };
            false
        }
    }
}

unsafe extern "C" fn byond_read_list(loc: *const CByondValue, out: *mut CByondValue, len: *mut u32) -> bool {
    read_list_export(loc, out, len, false)
}

unsafe extern "C" fn byond_write_list(loc: *const CByondValue, items: *const CByondValue, len: u32) -> bool {
    let (loc, items) = unsafe { (read(loc), vals(items, len)) };
    api(move |vm, cx| {
        let id = vm.list_id(loc)?;
        let f = vm.standalone(cx);
        // A vars list (and world.contents) can't be cut, so it can't be rewritten (t43).
        if id == WORLD_CONTENTS.data || f.vars_proxies.borrow().contains_key(&id) {
            return Err(ApiError::Runtime("special list may not be cut".into()));
        }
        let items: Vec<Val> = items.into_iter().map(|v| vm.live(v)).collect();
        let lists = f.lists();
        // In place of the old contents, associations included (t14).
        let old = lists.len(id);
        lists.cut(id, 0..old);
        lists.append(id, &items, &[]);
        Ok(())
    })
    .is_some()
}

unsafe extern "C" fn byond_read_list_assoc(loc: *const CByondValue, out: *mut CByondValue, len: *mut u32) -> bool {
    read_list_export(loc, out, len, true)
}

unsafe extern "C" fn byond_read_list_index(loc: *const CByondValue, idx: *const CByondValue, out: *mut CByondValue) -> bool {
    let (loc, idx) = unsafe { (read(loc), read(idx)) };
    match api(move |vm, cx| vm.api_list_index(cx, loc, idx, None).map(|v| SendValue(vm.to_c(v)))) {
        Some(v) => {
            unsafe { write(out, v.0) };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn byond_write_list_index(loc: *const CByondValue, idx: *const CByondValue, val: *const CByondValue) -> bool {
    let (loc, idx, val) = unsafe { (read(loc), read(idx), read(val)) };
    api(move |vm, cx| vm.api_list_index(cx, loc, idx, Some(val))).is_some()
}

/// rustyond has no DM pointers (`&x`), so no value is ever one.
unsafe extern "C" fn byond_read_pointer(_ptr: *const CByondValue, _out: *mut CByondValue) -> bool {
    set_last_error("[rustyond] pointers are not supported");
    false
}

unsafe extern "C" fn byond_write_pointer(_ptr: *const CByondValue, _val: *const CByondValue) -> bool {
    set_last_error("[rustyond] pointers are not supported");
    false
}

fn call_out(out: *mut CByondValue, v: Option<SendValue>) -> bool {
    match v {
        Some(v) => {
            unsafe { write(out, v.0) };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn byond_call_proc(
    src: *const CByondValue,
    name: *const c_char,
    arg: *const CByondValue,
    n: u32,
    out: *mut CByondValue,
) -> bool {
    let (src, name, args) = unsafe { (read(src), text_arg(name), vals(arg, n)) };
    call_out(out, api(move |vm, cx| Ok(SendValue(vm.to_c(vm.api_call_proc(cx, src, &name, args))))))
}

unsafe extern "C" fn byond_call_proc_by_str_id(
    src: *const CByondValue,
    name: u32,
    arg: *const CByondValue,
    n: u32,
    out: *mut CByondValue,
) -> bool {
    let (src, args) = unsafe { (read(src), vals(arg, n)) };
    call_out(out, api(move |vm, cx| Ok(SendValue(vm.to_c(vm.api_call_proc(cx, src, &vm.string_of(name), args))))))
}

unsafe extern "C" fn byond_call_global_proc(name: *const c_char, arg: *const CByondValue, n: u32, out: *mut CByondValue) -> bool {
    let (name, args) = unsafe { (text_arg(name), vals(arg, n)) };
    call_out(out, api(move |vm, cx| Ok(SendValue(vm.to_c(vm.api_call_global(cx, &name, args))))))
}

unsafe extern "C" fn byond_call_global_proc_by_str_id(name: u32, arg: *const CByondValue, n: u32, out: *mut CByondValue) -> bool {
    let args = unsafe { vals(arg, n) };
    call_out(out, api(move |vm, cx| Ok(SendValue(vm.to_c(vm.api_call_global(cx, &vm.string_of(name), args))))))
}

unsafe extern "C" fn byond_to_string(src: *const CByondValue, buf: *mut c_char, buflen: *mut u32) -> bool {
    let src = unsafe { read(src) };
    let Some(text) = api(move |vm, _| Ok(vm.api_text(vm.live(src)))) else {
        unsafe { write(buflen, 0) };
        return false;
    };
    let bytes = text.as_bytes();
    let need = bytes.len() as u32 + 1;
    let have = if buflen.is_null() { 0 } else { unsafe { *buflen } };
    unsafe { write(buflen, need) };
    if buf.is_null() || have < need {
        return false;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast::<u8>(), bytes.len());
        *buf.add(bytes.len()) = 0;
    }
    true
}

unsafe extern "C" fn byond_return(waiting: *const CByondValue, retval: *const CByondValue) -> bool {
    let (waiting, value) = unsafe { (read_c(waiting), read(retval)) };
    if waiting.ty != CALLEE_TYPE {
        set_last_error("not a waiting proc");
        return false;
    }
    api(move |_, _| {
        AWAITS.with(|a| match a.borrow_mut().get_mut(&waiting.data) {
            Some(slot) if slot.result.is_none() => {
                slot.result = Some(value);
                Ok(true)
            }
            _ => Ok(false),
        })
    })
    .unwrap_or(false)
}

unsafe fn xyz(p: *const CByondXYZ) -> (f32, f32, f32) {
    let c = if p.is_null() { CByondXYZ::default() } else { unsafe { *p } };
    (c.x as f32, c.y as f32, c.z as f32)
}

unsafe extern "C" fn byond_block(c1: *const CByondXYZ, c2: *const CByondXYZ, out: *mut CByondValue, len: *mut u32) -> bool {
    let (a, b) = unsafe { (xyz(c1), xyz(c2)) };
    match api(move |vm, cx| {
        let stack = [a.0, a.1, a.2, b.0, b.1, b.2].map(Val::num).to_vec();
        let list = vm.run_ops(cx, stack, &[0x170, 0x12]).map_err(ApiError::Runtime)?;
        let items = vm.standalone(cx).list_items(list.data);
        Ok(items.into_iter().map(|v| SendValue(vm.to_c(v))).collect::<Vec<_>>())
    }) {
        Some(items) => unsafe { fill(items.into_iter().map(|v| v.0).collect(), out, len) },
        None => {
            unsafe { write(len, 0) };
            false
        }
    }
}

unsafe extern "C" fn value_is_type(src: *const CByondValue, ty: *const c_char) -> bool {
    let (src, ty) = unsafe { (read(src), text_arg(ty)) };
    api(move |vm, _| {
        // Instances of a class only: istype(L, "/list") is 0 here (t20).
        let Some(class) = vm.class_paths.iter().position(|p| *p == ty) else { return Ok(false) };
        if src.tag != 0x29 {
            return Ok(false);
        }
        let mut c = vm.objects.borrow().get(src.data as usize).map(|s| s.class_id as usize);
        for _ in 0..256 {
            match c {
                Some(id) if id == class => return Ok(true),
                Some(id) => {
                    let parent = vm.class_parents.get(id).copied().map(|p| p as usize);
                    c = parent.filter(|p| *p != 0xFFFF && *p < vm.class_paths.len());
                }
                None => break,
            }
        }
        Ok(false)
    })
    .unwrap_or(false)
}

unsafe extern "C" fn byond_length(src: *const CByondValue, out: *mut CByondValue) -> bool {
    let src = unsafe { read(src) };
    call_out(out, api(move |vm, cx| {
        let v = vm.run_ops(cx, vec![src], &[0x6d, 0x12]).map_err(ApiError::Runtime)?;
        Ok(SendValue(vm.to_c(v)))
    }))
}

unsafe extern "C" fn byond_locate_in(ty: *const CByondValue, list: *const CByondValue, out: *mut CByondValue) -> bool {
    // No list: locate(type) searches the world.
    let (ty, list) = unsafe { (read(ty), if list.is_null() { WORLD } else { read(list) }) };
    call_out(out, api(move |vm, cx| {
        let v = vm.run_ops(cx, vec![ty, list], &[0x97, 0x12]).map_err(ApiError::Runtime)?;
        vm.note_ref(cx, v);
        Ok(SendValue(vm.to_c(v)))
    }))
}

unsafe extern "C" fn byond_locate_xyz(c: *const CByondXYZ, out: *mut CByondValue) -> bool {
    let (x, y, z) = unsafe { xyz(c) };
    let v = api(move |vm, _| {
        let t = vm.turf_at(x as i32, y as i32, z as i32).map_or_else(Val::null, Val::object);
        Ok(SendValue(vm.to_c(t)))
    });
    unsafe { write(out, v.map_or(C_NULL, |v| v.0)) };
    true
}

unsafe extern "C" fn byond_new(ty: *const CByondValue, arg: *const CByondValue, n: u32, out: *mut CByondValue) -> bool {
    let (ty, args) = unsafe { (read(ty), vals(arg, n)) };
    call_out(out, api(move |vm, cx| vm.api_new(cx, ty, args).map(|v| SendValue(vm.to_c(v)))))
}

unsafe extern "C" fn byond_new_arglist(ty: *const CByondValue, arglist: *const CByondValue, out: *mut CByondValue) -> bool {
    let (ty, list) = unsafe { (read(ty), read(arglist)) };
    call_out(out, api(move |vm, cx| {
        let args = if list.tag == 0x28 { vm.standalone(cx).list_items(list.data) } else { Vec::new() };
        // A plain arglist binds positionally; keyed items become named arguments
        // through the New opcode's arglist form.
        let has_keys = list.tag == 0x28 && vm.standalone(cx).lists().values_of(list.data).iter().any(|(k, _)| k.tag == 0x06);
        if has_keys {
            let ty = if ty.tag == 0x06 { vm.run_ops(cx, vec![ty], &[0x10a, 0x12]).map_err(ApiError::Runtime)? } else { ty };
            let v = vm.run_ops(cx, vec![ty, list], &[0xcf, 0x12]).map_err(ApiError::Runtime)?;
            vm.note_ref(cx, v);
            return Ok(SendValue(vm.to_c(v)));
        }
        vm.api_new(cx, ty, args).map(|v| SendValue(vm.to_c(v)))
    }))
}

unsafe extern "C" fn byond_refcount(src: *const CByondValue, out: *mut u32) -> bool {
    let src = unsafe { read(src) };
    match api(move |vm, cx| Ok(vm.api_refcount(cx, src))) {
        Some(n) => {
            unsafe { write(out, n) };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn byond_xyz(src: *const CByondValue, out: *mut CByondXYZ) -> bool {
    let src = unsafe { read(src) };
    match api(move |vm, cx| {
        let src = vm.live(src);
        let f = vm.standalone(cx);
        if src.tag != 0x29 || !matches!(object_tag(&f, src.data), 0x08..=0x0B) {
            return Err(ApiError::Plain("not an atom".into()));
        }
        let (x, y, z) = atom_coords(&f, src.data).unwrap_or((0, 0, 0));
        Ok(CByondXYZ { x: x as i16, y: y as i16, z: z as i16, junk: 0 })
    }) {
        Some(c) => {
            unsafe { write(out, c) };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn byond_pixloc(src: *const CByondValue, out: *mut CByondPixLoc) -> bool {
    let src = unsafe { read(src) };
    match api(move |vm, cx| vm.api_pixloc(cx, src, None)) {
        Some(p) => {
            unsafe { write(out, p) };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn byond_bound_pixloc(src: *const CByondValue, dir: u8, out: *mut CByondPixLoc) -> bool {
    let src = unsafe { read(src) };
    match api(move |vm, cx| vm.api_pixloc(cx, src, Some(dir))) {
        Some(p) => {
            unsafe { write(out, p) };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn value_inc_ref(src: *const CByondValue) {
    let src = unsafe { read(src) };
    api(move |vm, _| {
        if vm.refcounted(src) {
            PERSISTENT.with(|t| *t.borrow_mut().entry(key(src)).or_insert(0) += 1);
        }
        Ok(())
    });
}

fn dec(table: &'static std::thread::LocalKey<RefCell<HashMap<(u8, u32), u32>>>, v: Val) {
    table.with(|t| {
        let mut t = t.borrow_mut();
        if let Some(n) = t.get_mut(&key(v)) {
            *n -= 1;
            if *n == 0 {
                t.remove(&key(v));
                crate::runtime::refcount::candidate(v);
            }
        }
    });
}

unsafe extern "C" fn value_dec_ref(src: *const CByondValue) {
    let src = unsafe { read(src) };
    api(move |_, _| {
        dec(&PERSISTENT, src);
        Ok(())
    });
}

unsafe extern "C" fn value_dec_temp_ref(src: *const CByondValue) {
    // "Only works on the main thread. Does nothing on other threads."
    if on_vm_thread() {
        dec(&TEMPORARY, unsafe { read(src) });
    }
}

unsafe extern "C" fn byond_test_ref(src: *mut CByondValue) -> bool {
    let v = unsafe { read(src) };
    let ok = api(move |vm, _| Ok(vm.api_test_ref(v))).unwrap_or(false);
    if !ok {
        unsafe { write(src, C_NULL) };
    }
    ok
}

unsafe extern "C" fn byond_crash(msg: *const c_char) {
    let msg = unsafe { text_arg(msg) };
    if on_vm_thread() && current().is_some_and(|cx| cx.caller_proc.is_some()) {
        with_top(|top| {
            if top.abort.is_none() {
                top.abort = Some(msg);
            }
        });
    } else {
        set_last_error(&msg);
    }
}

/// Every export, in byondapi.h order: the shim's export table and slot order.
fn exports() -> [(&'static str, *const ()); 54] {
    [
        ("Byond_LastError", byond_last_error as *const ()),
        ("Byond_GetVersion", byond_get_version as *const ()),
        ("Byond_GetDMBVersion", byond_get_dmb_version as *const ()),
        ("ByondValue_Clear", value_clear as *const ()),
        ("ByondValue_Type", value_type as *const ()),
        ("ByondValue_IsNull", value_is_null as *const ()),
        ("ByondValue_IsNum", value_is_num as *const ()),
        ("ByondValue_IsStr", value_is_str as *const ()),
        ("ByondValue_IsList", value_is_list as *const ()),
        ("ByondValue_IsTrue", value_is_true as *const ()),
        ("ByondValue_GetNum", value_get_num as *const ()),
        ("ByondValue_GetRef", value_get_ref as *const ()),
        ("ByondValue_SetNum", value_set_num as *const ()),
        ("ByondValue_SetStr", value_set_str as *const ()),
        ("ByondValue_SetStrId", value_set_str_id as *const ()),
        ("ByondValue_SetRef", value_set_ref as *const ()),
        ("ByondValue_Equals", value_equals as *const ()),
        ("Byond_ThreadSync", byond_thread_sync as *const ()),
        ("Byond_GetStrId", byond_get_str_id as *const ()),
        ("Byond_AddGetStrId", byond_add_get_str_id as *const ()),
        ("Byond_ReadVar", byond_read_var as *const ()),
        ("Byond_ReadVarByStrId", byond_read_var_by_str_id as *const ()),
        ("Byond_WriteVar", byond_write_var as *const ()),
        ("Byond_WriteVarByStrId", byond_write_var_by_str_id as *const ()),
        ("Byond_CreateList", byond_create_list as *const ()),
        ("Byond_ReadList", byond_read_list as *const ()),
        ("Byond_WriteList", byond_write_list as *const ()),
        ("Byond_ReadListAssoc", byond_read_list_assoc as *const ()),
        ("Byond_ReadListIndex", byond_read_list_index as *const ()),
        ("Byond_WriteListIndex", byond_write_list_index as *const ()),
        ("Byond_ReadPointer", byond_read_pointer as *const ()),
        ("Byond_WritePointer", byond_write_pointer as *const ()),
        ("Byond_CallProc", byond_call_proc as *const ()),
        ("Byond_CallProcByStrId", byond_call_proc_by_str_id as *const ()),
        ("Byond_CallGlobalProc", byond_call_global_proc as *const ()),
        ("Byond_CallGlobalProcByStrId", byond_call_global_proc_by_str_id as *const ()),
        ("Byond_ToString", byond_to_string as *const ()),
        ("Byond_Return", byond_return as *const ()),
        ("Byond_Block", byond_block as *const ()),
        ("ByondValue_IsType", value_is_type as *const ()),
        ("Byond_Length", byond_length as *const ()),
        ("Byond_LocateIn", byond_locate_in as *const ()),
        ("Byond_LocateXYZ", byond_locate_xyz as *const ()),
        ("Byond_New", byond_new as *const ()),
        ("Byond_NewArglist", byond_new_arglist as *const ()),
        ("Byond_Refcount", byond_refcount as *const ()),
        ("Byond_XYZ", byond_xyz as *const ()),
        ("Byond_PixLoc", byond_pixloc as *const ()),
        ("Byond_BoundPixLoc", byond_bound_pixloc as *const ()),
        ("ByondValue_IncRef", value_inc_ref as *const ()),
        ("ByondValue_DecRef", value_dec_ref as *const ()),
        ("ByondValue_DecTempRef", value_dec_temp_ref as *const ()),
        ("Byond_TestRef", byond_test_ref as *const ()),
        ("Byond_CRASH", byond_crash as *const ()),
    ]
}

/// The generated `byondcore.dll`.
mod shim {
    use std::sync::OnceLock;

    static LOADED: OnceLock<Result<(), String>> = OnceLock::new();

    pub(super) fn ensure() -> Result<(), String> {
        LOADED.get_or_init(load).clone()
    }

    const FILE_ALIGN: u32 = 0x200;
    const SECTION_ALIGN: u32 = 0x1000;
    const TEXT_RVA: u32 = 0x1000;
    const STUB: u32 = 8;

    fn align(v: u32, a: u32) -> u32 {
        v.div_ceil(a) * a
    }

    /// The layout: `.text` holds one `jmp [rip+slot]` stub per export followed by the
    /// export directory; `.data` holds the slots. Returns the image and the RVA of
    /// the slot table.
    pub(super) fn build(names: &[&str]) -> (Vec<u8>, u32) {
        let n = names.len() as u32;
        let stubs_len = n * STUB;
        // Export directory and its tables, right after the stubs.
        let dir_rva = TEXT_RVA + stubs_len;
        let funcs_rva = dir_rva + 40;
        let names_rva = funcs_rva + 4 * n;
        let ords_rva = names_rva + 4 * n;
        let mut strings_rva = ords_rva + 2 * n;
        let dll_name_rva = strings_rva;
        let dll_name = b"byondcore.dll\0";
        strings_rva += dll_name.len() as u32;
        // The loader binary-searches names, so the name table is sorted.
        let mut sorted: Vec<(usize, &str)> = names.iter().copied().enumerate().collect();
        sorted.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
        let mut name_rvas = Vec::new();
        let mut string_bytes = dll_name.to_vec();
        for (_, name) in &sorted {
            name_rvas.push(strings_rva);
            strings_rva += name.len() as u32 + 1;
            string_bytes.extend_from_slice(name.as_bytes());
            string_bytes.push(0);
        }
        let text_end = strings_rva;
        let text_vsize = text_end - TEXT_RVA;
        let data_rva = align(text_end, SECTION_ALIGN);
        let data_vsize = 8 * n;
        let image_size = data_rva + align(data_vsize, SECTION_ALIGN);

        let mut text = Vec::new();
        for i in 0..n {
            let stub_rva = TEXT_RVA + i * STUB;
            let slot_rva = data_rva + 8 * i;
            let disp = slot_rva as i64 - (stub_rva as i64 + 6);
            text.extend_from_slice(&[0xFF, 0x25]);
            text.extend_from_slice(&(disp as i32).to_le_bytes());
            text.extend_from_slice(&[0xCC, 0xCC]);
        }
        let push32 = |t: &mut Vec<u8>, v: u32| t.extend_from_slice(&v.to_le_bytes());
        // IMAGE_EXPORT_DIRECTORY
        push32(&mut text, 0); // Characteristics
        push32(&mut text, 0); // TimeDateStamp
        push32(&mut text, 0); // Major/MinorVersion
        push32(&mut text, dll_name_rva);
        push32(&mut text, 1); // Base
        push32(&mut text, n); // NumberOfFunctions
        push32(&mut text, n); // NumberOfNames
        push32(&mut text, funcs_rva);
        push32(&mut text, names_rva);
        push32(&mut text, ords_rva);
        for i in 0..n {
            push32(&mut text, TEXT_RVA + i * STUB);
        }
        for rva in &name_rvas {
            push32(&mut text, *rva);
        }
        for (index, _) in &sorted {
            text.extend_from_slice(&(*index as u16).to_le_bytes());
        }
        text.extend_from_slice(&string_bytes);
        debug_assert_eq!(text.len() as u32, text_vsize);

        let text_raw = align(text_vsize, FILE_ALIGN);
        let data_raw = align(data_vsize, FILE_ALIGN);
        let headers = FILE_ALIGN;
        let mut img = vec![0u8; (headers + text_raw + data_raw) as usize];
        let put16 = |img: &mut Vec<u8>, at: usize, v: u16| img[at..at + 2].copy_from_slice(&v.to_le_bytes());
        let put32 = |img: &mut Vec<u8>, at: usize, v: u32| img[at..at + 4].copy_from_slice(&v.to_le_bytes());
        let put64 = |img: &mut Vec<u8>, at: usize, v: u64| img[at..at + 8].copy_from_slice(&v.to_le_bytes());
        img[0] = b'M';
        img[1] = b'Z';
        put32(&mut img, 0x3C, 0x40);
        img[0x40..0x44].copy_from_slice(b"PE\0\0");
        let coff = 0x44;
        put16(&mut img, coff, 0x8664); // AMD64
        put16(&mut img, coff + 2, 2); // sections
        put16(&mut img, coff + 16, 240); // SizeOfOptionalHeader
        put16(&mut img, coff + 18, 0x2022); // EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE | DLL
        let opt = coff + 20;
        put16(&mut img, opt, 0x20B); // PE32+
        img[opt + 2] = 14; // linker version
        put32(&mut img, opt + 4, text_raw); // SizeOfCode
        put32(&mut img, opt + 8, data_raw); // SizeOfInitializedData
        put32(&mut img, opt + 16, 0); // AddressOfEntryPoint: none
        put32(&mut img, opt + 20, TEXT_RVA); // BaseOfCode
        put64(&mut img, opt + 24, 0x1_8000_0000); // ImageBase
        put32(&mut img, opt + 32, SECTION_ALIGN);
        put32(&mut img, opt + 36, FILE_ALIGN);
        put16(&mut img, opt + 40, 6); // OS version
        put16(&mut img, opt + 48, 6); // subsystem version
        put32(&mut img, opt + 56, image_size);
        put32(&mut img, opt + 60, headers);
        put16(&mut img, opt + 68, 2); // IMAGE_SUBSYSTEM_WINDOWS_GUI
        // HIGH_ENTROPY_VA | DYNAMIC_BASE | NX_COMPAT: the stubs are RIP-relative, so
        // the image needs no relocations wherever it loads.
        put16(&mut img, opt + 70, 0x0160);
        put64(&mut img, opt + 72, 0x10_0000);
        put64(&mut img, opt + 80, 0x1000);
        put64(&mut img, opt + 88, 0x10_0000);
        put64(&mut img, opt + 96, 0x1000);
        put32(&mut img, opt + 108, 16); // NumberOfRvaAndSizes
        put32(&mut img, opt + 112, dir_rva); // export directory
        put32(&mut img, opt + 116, text_end - dir_rva);
        let sec = opt + 240;
        let section = |img: &mut Vec<u8>, at: usize, name: &[u8], vsize: u32, rva: u32, raw: u32, ptr: u32, flags: u32| {
            img[at..at + name.len()].copy_from_slice(name);
            img[at + 8..at + 12].copy_from_slice(&vsize.to_le_bytes());
            img[at + 12..at + 16].copy_from_slice(&rva.to_le_bytes());
            img[at + 16..at + 20].copy_from_slice(&raw.to_le_bytes());
            img[at + 20..at + 24].copy_from_slice(&ptr.to_le_bytes());
            img[at + 36..at + 40].copy_from_slice(&flags.to_le_bytes());
        };
        section(&mut img, sec, b".text", text_vsize, TEXT_RVA, text_raw, headers, 0x6000_0020);
        section(&mut img, sec + 40, b".data", data_vsize, data_rva, data_raw, headers + text_raw, 0xC000_0040);
        let t = headers as usize;
        img[t..t + text.len()].copy_from_slice(&text);
        (img, data_rva)
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    fn load() -> Result<(), String> {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LoadLibraryW(name: *const u16) -> *mut core::ffi::c_void;
            fn GetLastError() -> u32;
        }
        let exports = super::exports();
        let names: Vec<&str> = exports.iter().map(|(n, _)| *n).collect();
        let (image, slots_rva) = build(&names);
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for b in &image {
            hash = (hash ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
        }
        let dir = std::env::temp_dir().join(format!("rustyond-byondapi-{hash:016x}"));
        let path = dir.join("byondcore.dll");
        if std::fs::read(&path).ok().as_deref() != Some(&image[..]) {
            std::fs::create_dir_all(&dir).map_err(|e| format!("[rustyond] byondapi: cannot create {}: {e}", dir.display()))?;
            let tmp = dir.join(format!("byondcore.{}.tmp", std::process::id()));
            std::fs::write(&tmp, &image).map_err(|e| format!("[rustyond] byondapi: cannot write {}: {e}", tmp.display()))?;
            // Another rustyond may have put the same file there meanwhile.
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        // Hold the file open with read sharing only while checking and loading it, so
        // nothing can replace or rewrite it between the check and LoadLibrary.
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let mut guard = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .map_err(|e| format!("[rustyond] byondapi: cannot open {}: {e}", path.display()))?;
        let mut held = Vec::new();
        guard.read_to_end(&mut held).map_err(|e| format!("[rustyond] byondapi: cannot read {}: {e}", path.display()))?;
        if held != image {
            return Err(format!("[rustyond] byondapi: {} does not hold the expected image", path.display()));
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated path; the image has no entry point.
        let base = unsafe { LoadLibraryW(wide.as_ptr()) };
        drop(guard);
        if base.is_null() {
            let code = unsafe { GetLastError() };
            return Err(format!("[rustyond] byondapi: cannot load {} (error {code})", path.display()));
        }
        for (i, (_, f)) in exports.iter().enumerate() {
            // SAFETY: the slot table is the writable .data section laid out by build().
            unsafe {
                let slot = (base as *mut u8).add(slots_rva as usize + 8 * i) as *mut *const ();
                slot.write_volatile(*f);
            }
        }
        Ok(())
    }

    #[cfg(not(all(windows, target_arch = "x86_64")))]
    fn load() -> Result<(), String> {
        Err("[rustyond] byondapi is only implemented for 64-bit Windows so far".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_function_prefixes() {
        assert_eq!(parse_function("byond:f"), Some(("f", false)));
        assert_eq!(parse_function("@byond:f"), Some(("f", false)));
        assert_eq!(parse_function("byond:@f"), Some(("f", false)));
        assert_eq!(parse_function("byond,await:g"), Some(("g", true)));
        assert_eq!(parse_function("file_read"), None);
    }

    #[test]
    fn exception_text_matches_dd() {
        assert_eq!(
            describe_exception("undefined variable /datum/thing/var/nonexistent"),
            "undefined variable /datum/thin... (/exception)"
        );
        assert_eq!(describe_exception("Cannot read null.x"), "Cannot read null.x (/exception)");
        assert_eq!(
            describe_exception("Cannot create objects of type null."),
            "Cannot create objects of type ... (/exception)"
        );
    }

    #[test]
    fn value_types_round_trip() {
        for (ty, tag) in [(0x01u8, 0x29u8), (0x02, 0x29), (0x21, 0x29), (0x0F, 0x28), (0x06, 0x06), (0x2A, 0x2A), (0x20, 0x20)] {
            assert_eq!(from_c(CByondValue { ty, junk: [0; 3], data: 7 }), Val { tag, data: 7 });
        }
    }

    #[test]
    fn shim_image_exports_every_name_sorted() {
        let exports = exports();
        let names: Vec<&str> = exports.iter().map(|(n, _)| *n).collect();
        let (img, slots) = shim::build(&names);
        assert_eq!(&img[0..2], b"MZ");
        let opt = 0x44 + 20;
        let dir_rva = u32::from_le_bytes(img[opt + 112..opt + 116].try_into().unwrap());
        // .text starts at file offset 0x200 for RVA 0x1000.
        let off = |rva: u32| (rva - 0x1000 + 0x200) as usize;
        let rd = |at: usize| u32::from_le_bytes(img[at..at + 4].try_into().unwrap());
        let d = off(dir_rva);
        assert_eq!(rd(d + 20) as usize, names.len());
        let (funcs, name_tab, ords) = (off(rd(d + 28)), off(rd(d + 32)), off(rd(d + 36)));
        let mut prev = String::new();
        for i in 0..names.len() {
            let s = off(rd(name_tab + 4 * i));
            let end = img[s..].iter().position(|&b| b == 0).unwrap();
            let name = std::str::from_utf8(&img[s..s + end]).unwrap().to_owned();
            assert!(name > prev, "names sorted");
            let ord = u16::from_le_bytes(img[ords + 2 * i..ords + 2 * i + 2].try_into().unwrap()) as usize;
            assert_eq!(names[ord], name);
            // The stub jumps through the slot for that export.
            let stub_rva = rd(funcs + 4 * ord);
            let st = off(stub_rva);
            assert_eq!(&img[st..st + 2], &[0xFF, 0x25]);
            let disp = i32::from_le_bytes(img[st + 2..st + 6].try_into().unwrap());
            assert_eq!((stub_rva as i64 + 6 + disp as i64) as u32, slots + 8 * ord as u32);
            prev = name;
        }
    }
}
