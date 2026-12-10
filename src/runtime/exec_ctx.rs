//! State of one executing DM call chain, including native callbacks into that chain.
use super::byondapi::Ctx;
use super::errors::{ErrorOrigin, TraceFrame};
use super::region_profile::RegionExec;
use super::state::{Frame, Val, Vm, WorldOwner};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

pub(crate) struct ExecCtx {
    #[cfg(feature = "vm-counters")]
    pub(crate) scopes: crate::vm_counters::scopes::Scopes,
    /// Empty locals and operand stacks from completed calls, reused by nested invocations.
    pub(super) call_buffers: RefCell<Vec<super::state::CallBuffers>>,
    pub(super) cur_proc: Cell<usize>,
    pub(super) call_stack: RefCell<Vec<usize>>,
    /// A callee slept. Save the enclosing continuation and unwind.
    pub(crate) suspended: Cell<bool>,
    /// Open tries on the native stack and in the outer frames of a resumed chain.
    pub(super) open_tries: Cell<usize>,
    pub(super) pending_throw: Cell<Option<Val>>,
    pub(super) host_roots: RefCell<Vec<Val>>,
    /// Counted operand roots held across reentrant callbacks (e.g. `operator[]=`
    /// and uncaught `world/Error` during indexed writes). Visible to `refcount()`.
    pub(super) counted_roots: RefCell<Vec<Val>>,
    pub(super) in_error_handler: Cell<bool>,
    /// The obstacle from Cross that the built-in Move will bump.
    pub(super) move_obstacle: Cell<Option<Val>>,
    pub(super) trace: RefCell<Vec<TraceFrame>>,
    pub(super) error_origin: RefCell<Option<ErrorOrigin>>,
    /// Savefile Index binding (object, key, frame address, operand-stack position).
    pub(super) last_savefile_slot: RefCell<Option<(u32, String, usize, usize)>>,
    /// Frame responsible for a reference-count zero transition.
    pub(super) current_frame: Cell<usize>,
    /// Small worlds check released public references before the next instruction.
    /// The tick collector disables this path for the remainder of the world.
    pub(super) text_dispatch: Cell<super::refcount::TextDispatch>,
    pub(super) text_settles: Cell<u64>,
    /// Cleared on entry to the public native API, including foreign requests
    /// when serviced on the VM thread, before nested DM can run.
    pub(super) private_native_arg: Cell<bool>,
    /// First list ID that could have been allocated by the current call.
    pub(super) first_frame_list: Cell<u32>,
    pub(super) first_frame_object: Cell<u32>,
    pub(super) released_locals: RefCell<Vec<(usize, u32)>>,
    /// Caller roots registered by ActiveFrame guards, innermost last.
    pub(super) active: RefCell<Vec<*const Frame>>,
    pub(super) ctx: RefCell<Vec<Ctx>>,
    /// Consume waitfor=0 on the next Byondapi proc call.
    pub(super) nowait: Cell<bool>,
    /// First return following a Byondapi await also ends the caller.
    pub(super) extra_return: Cell<bool>,
    pub(super) appearance_write: Cell<bool>,
    pub(super) appearance_ref_used: Cell<bool>,
    pub(super) animate_write: Cell<bool>,
    pub(super) animate_call: Cell<u64>,
    /// Suspended ancestors for the sampling profiler.
    pub(crate) parents: RefCell<Vec<usize>>,
    pub(super) region: RegionExec,
    /// World this execution context belongs to, for FFI/legacy callbacks without a Vm handle.
    pub(super) world: RefCell<Weak<WorldOwner>>,
    /// Monotonic count of hard-deleted values (`del()` objects, killed lists,
    /// expired special views). Active frames compare against this to scrub
    /// their own slots and abort if their `src` was deleted.
    pub(super) hard_delete_epoch: Cell<u64>,
    /// Epoch corresponding to index 0 of `recent_hard_deletes`.
    pub(super) hard_delete_base: Cell<u64>,
    /// Active interpreter/resume scopes on the Rust stack.
    pub(super) hard_delete_depth: Cell<usize>,
    /// Values hard-deleted while at least one execution scope is active, tagged
    /// with the `hard_delete_epoch` at which they were recorded.
    pub(super) recent_hard_deletes: RefCell<Vec<(u64, Val)>>,
    /// Shrunk TileMap coordinate bounds `(keep_x, keep_y, keep_z)` recorded
    /// while an execution scope is active, tagged with `hard_delete_epoch`.
    pub(super) recent_shrunk_tiles: RefCell<Vec<(u64, (u16, u16, u16))>>,
}

thread_local! {
    // Native entry points and frame-only helpers have no Vm argument. Select the
    // same allocation as vm.exec for the duration of the VM's run on this thread.
    static SELECTED: RefCell<Option<Rc<ExecCtx>>> = const { RefCell::new(None) };
}

impl ExecCtx {
    /// The proc index the VM is executing, for engine code outside `runtime` that parks a frame.
    pub(crate) fn current_proc(&self) -> usize {
        self.cur_proc.get()
    }

    #[cfg(test)]
    pub(crate) fn set_test_proc(&self, proc: usize) {
        self.cur_proc.set(proc);
    }

    /// Mirror only the numeric DM frame identity for the fatal handler. No VM borrow is
    /// allowed from a native exception, including one on another thread.
    pub(super) fn track_proc(&self, proc: usize) -> ProcScope {
        crate::crash_record::set_proc(proc as u32);
        ProcScope(self.cur_proc.get() as u32)
    }

    pub(crate) fn new() -> Self {
        Self {
            #[cfg(feature = "vm-counters")]
            scopes: Default::default(),
            call_buffers: Default::default(),
            cur_proc: Cell::new(usize::MAX),
            call_stack: Default::default(),
            suspended: Default::default(),
            open_tries: Default::default(),
            pending_throw: Default::default(),
            host_roots: Default::default(),
            counted_roots: Default::default(),
            in_error_handler: Default::default(),
            move_obstacle: Default::default(),
            trace: Default::default(),
            error_origin: Default::default(),
            last_savefile_slot: Default::default(),
            current_frame: Default::default(),
            private_native_arg: Cell::new(false),
            text_dispatch: Cell::new(super::refcount::TextDispatch::Ready),
            text_settles: Default::default(),
            first_frame_list: Cell::new(u32::MAX),
            first_frame_object: Cell::new(u32::MAX),
            released_locals: Default::default(),
            active: Default::default(),
            ctx: Default::default(),
            nowait: Default::default(),
            extra_return: Default::default(),
            appearance_write: Default::default(),
            appearance_ref_used: Default::default(),
            animate_write: Default::default(),
            animate_call: Default::default(),
            parents: Default::default(),
            region: Default::default(),
            world: RefCell::new(Weak::new()),
            hard_delete_epoch: Cell::new(0),
            hard_delete_base: Cell::new(0),
            hard_delete_depth: Cell::new(0),
            recent_hard_deletes: Default::default(),
            recent_shrunk_tiles: Default::default(),
        }
    }

    pub(super) fn enter_hard_delete_scope(&self) -> HardDeleteScope<'_> {
        self.hard_delete_depth.set(self.hard_delete_depth.get() + 1);
        HardDeleteScope(self)
    }

    pub(super) fn record_hard_deletes(&self, vals: &[Val]) {
        if vals.is_empty() {
            return;
        }
        let next = self.hard_delete_epoch.get() + 1;
        self.hard_delete_epoch.set(next);
        if self.hard_delete_depth.get() > 0 {
            let mut recent = self.recent_hard_deletes.borrow_mut();
            recent.extend(vals.iter().copied().map(|v| (next, v)));
        } else {
            self.hard_delete_base.set(next);
        }
    }

    pub(super) fn record_shrunk_tiles(&self, keep: (u16, u16, u16)) {
        let next = self.hard_delete_epoch.get() + 1;
        self.hard_delete_epoch.set(next);
        if self.hard_delete_depth.get() > 0 {
            self.recent_shrunk_tiles.borrow_mut().push((next, keep));
        } else {
            self.hard_delete_base.set(next);
        }
    }

    pub(super) fn with_hard_deletes_since<R>(
        &self,
        since_epoch: u64,
        visit: impl FnOnce(&[(u64, Val)], &[(u64, (u16, u16, u16))]) -> R,
    ) -> R {
        let vals = self.recent_hard_deletes.borrow();
        let v_start = vals.partition_point(|&(ep, _)| ep <= since_epoch);
        let tiles = self.recent_shrunk_tiles.borrow();
        let t_start = tiles.partition_point(|&(ep, _)| ep <= since_epoch);
        visit(&vals[v_start..], &tiles[t_start..])
    }

    pub(crate) fn set_world(&self, world: &Rc<WorldOwner>) {
        *self.world.borrow_mut() = Rc::downgrade(world);
    }

    pub(crate) fn world(&self) -> Option<Rc<WorldOwner>> {
        self.world.borrow().upgrade()
    }

    pub(crate) fn current_world() -> Option<Rc<WorldOwner>> {
        Self::try_current()?.world()
    }

    #[cfg(test)]
    pub(crate) fn bind(self: &Rc<Self>) -> Binding {
        Binding {
            previous: SELECTED.replace(Some(Rc::clone(self))),
            world_restore: None,
        }
    }

    pub(crate) fn bind_world(self: &Rc<Self>, world: &Rc<WorldOwner>) -> Binding {
        let previous_world = self.world.replace(Rc::downgrade(world));
        Binding {
            previous: SELECTED.replace(Some(Rc::clone(self))),
            world_restore: Some((Rc::clone(self), previous_world)),
        }
    }

    pub(crate) fn try_current() -> Option<Rc<Self>> {
        SELECTED
            .try_with(|slot| slot.borrow().clone())
            .ok()
            .flatten()
    }

    pub(crate) fn current() -> Rc<Self> {
        Self::try_current().expect("DM execution requires a bound ExecCtx")
    }
}

pub(super) struct ProcScope(u32);

impl Drop for ProcScope {
    fn drop(&mut self) {
        crate::crash_record::set_proc(self.0);
    }
}

pub(super) struct HardDeleteScope<'a>(&'a ExecCtx);

impl Drop for HardDeleteScope<'_> {
    fn drop(&mut self) {
        let next = self.0.hard_delete_depth.get().saturating_sub(1);
        self.0.hard_delete_depth.set(next);
        if next == 0 {
            let mut recent = self.0.recent_hard_deletes.borrow_mut();
            if !recent.is_empty() {
                recent.clear();
            }
            let mut shrunk = self.0.recent_shrunk_tiles.borrow_mut();
            if !shrunk.is_empty() {
                shrunk.clear();
            }
            self.0.hard_delete_base.set(self.0.hard_delete_epoch.get());
        }
    }
}

#[must_use]
pub(crate) struct Binding {
    previous: Option<Rc<ExecCtx>>,
    world_restore: Option<(Rc<ExecCtx>, Weak<WorldOwner>)>,
}

// The host lifecycle code still reads vm.suspended when it parks a login.
// Forward that access to the same cell used by the interpreter.
impl std::ops::Deref for Vm<'_> {
    type Target = ExecCtx;

    fn deref(&self) -> &ExecCtx {
        &self.exec
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        SELECTED.set(self.previous.take());
        if let Some((exec, previous_world)) = self.world_restore.take() {
            exec.world.replace(previous_world);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn callbacks_follow_nested_bindings_and_unwind() {
        let first = Rc::new(ExecCtx::new());
        let second = Rc::new(ExecCtx::new());
        assert!(ExecCtx::try_current().is_none());
        {
            let _outer = first.bind();
            first.nowait.set(true);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _inner = second.bind();
                assert!(!ExecCtx::current().nowait.get());
                ExecCtx::current().current_frame.set(17);
                panic!("unwind the inner VM");
            }));
            assert!(result.is_err());
            assert_eq!(second.current_frame.get(), 17);
            assert_eq!(ExecCtx::current().current_frame.get(), 0);
            assert!(ExecCtx::current().nowait.get());
        }
        assert!(ExecCtx::try_current().is_none());
    }

    #[test]
    fn execution_storage_is_never_declared_on_vm_or_in_thread_locals() {
        use fancy_regex::Regex;
        let names = [
            "cur_proc",
            "call_stack",
            "suspended",
            "open_tries",
            "pending_throw",
            "in_error_handler",
            "move_obstacle",
            "trace",
            "error_origin",
            "last_savefile_slot",
            "CURRENT_FRAME",
            "ACTIVE",
            "CTX",
            "NOWAIT",
            "EXTRA_RETURN",
            "APPEARANCE_WRITE",
            "ANIMATE_WRITE",
            "ANIMATE_CALL",
            "PARENTS",
        ];
        let blocks = Regex::new(
            r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?(?:struct\s+Vm\b[^{;]*|(?:std::)?thread_local!\s*)\{",
        ).unwrap();
        // Scan the body at declaration depth. A const initializer can itself have
        // braces and a comment or string can contain arbitrary punctuation.
        let token =
            Regex::new(r#"(?s)//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\])*"|[{}]|([A-Za-z_]\w*)\s*:(?!:)"#)
                .unwrap();
        let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    for block in blocks.find_iter(&source) {
                        let mut depth = 1;
                        for item in token.captures_iter(&source[block.unwrap().end()..]) {
                            let item = item.unwrap();
                            match item.get(0).unwrap().as_str() {
                                "{" => depth += 1,
                                "}" if depth == 1 => break,
                                "}" => depth -= 1,
                                _ if depth == 1 => {
                                    if let Some(name) = item.get(1) {
                                        assert!(
                                            !names.contains(&name.as_str()),
                                            "{} declares {} outside ExecCtx",
                                            path.display(),
                                            name.as_str()
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }
}
