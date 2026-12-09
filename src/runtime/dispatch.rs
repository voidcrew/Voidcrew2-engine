//! Procedure invocation and call dispatch.

use super::state::*;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;

#[derive(Clone, Copy)]
struct StaticCall {
    class: usize,
    method: Option<usize>,
    matrix_builtin: bool,
}

type DynamicCall = Cell<Option<(u32, usize, Option<usize>)>>;

pub(crate) struct MethodIndex<'a> {
    methods: Vec<HashMap<&'a str, usize>>,
    classes: Vec<Option<usize>>,
    /// A call operand names the same method for the lifetime of this DMB.
    /// Keep the last receiver class for each compiled operand.
    static_calls: Vec<Cell<Option<StaticCall>>>,
    /// Polymorphic sites alternate receiver classes, especially in subsystem loops.
    static_by_class: Box<[Cell<Option<(usize, StaticCall)>>]>,
    /// Interned name and live receiver class determine virtual dispatch.
    dynamic_calls: Box<[DynamicCall]>,
    last_destructor: Cell<Option<(usize, Option<usize>)>>,
    world: Option<usize>,
}

impl<'a> MethodIndex<'a> {
    fn new(vm: &Vm<'a>) -> Self {
        let procs = vm.proc_index;
        let paths = vm.class_paths;
        let mut methods = Vec::new();
        let owners: HashMap<_, _> = index_class_methods(procs, vm.procs, vm.strings).into_iter().map(|(path, row)| {
            let index = methods.len();
            methods.push(row);
            (path, index)
        }).collect();
        let classes = paths.iter().map(|path| owners.get(path.as_str()).copied()).collect();
        let count = procs.values().max().map_or(0, |last| last + 1);
        Self { methods, classes, world: owners.get("/world").copied(),
            last_destructor: Cell::new(None),
            dynamic_calls: vec![Cell::new(None); 1024].into_boxed_slice(),
            static_by_class: vec![Cell::new(None); 4096].into_boxed_slice(),
            static_calls: vec![Cell::new(None); count] }
    }

    fn dynamic_slot(&self, name: u32, class: usize) -> &DynamicCall {
        &self.dynamic_calls[(name as usize ^ class.wrapping_mul(31)) % self.dynamic_calls.len()]
    }

    fn static_slot(&self, id: usize, class: usize) -> &Cell<Option<(usize, StaticCall)>> {
        &self.static_by_class[(id ^ class.wrapping_mul(31)) % self.static_by_class.len()]
    }

    fn static_hit(&self, id: usize, class: usize) -> Option<StaticCall> {
        let last = self.static_calls.get(id)?;
        if let Some(hit) = last.get() && hit.class == class { return Some(hit); }
        let (operand, hit) = self.static_slot(id, class).get()?;
        (operand == id && hit.class == class).then_some(hit)
    }

    fn cached_call(&self, var: &Var, class: usize) -> Option<usize> {
        match *var {
            Var::StaticProc(id) => {
                let hit = self.static_hit(id as usize, class)?;
                // Native matrices can share a fallback class with ordinary datums.
                (!hit.matrix_builtin).then_some(hit.method.unwrap_or(id as usize))
            }
            Var::DynamicProc(id) | Var::Field(id) => {
                let (name, owner, resolved) = self.dynamic_slot(id, class).get()?;
                (name == id && owner == class).then_some(resolved).flatten()
            }
            _ => None,
        }
    }

    fn lookup(&self, row: Option<usize>, name: &str) -> Option<usize> {
        let methods = &self.methods[row?];
        methods.get(name).or_else(|| {
            if name.contains(' ') { methods.get(method_path(name).as_ref()) } else { None }
        }).copied()
    }
}

fn method_path(name: &str) -> Cow<'_, str> {
    if name.as_bytes().contains(&b' ') {
        Cow::Owned(name.replace(' ', "_"))
    } else {
        Cow::Borrowed(name)
    }
}

fn index_class_methods<'a>(
    procs: &'a HashMap<String, usize>,
    metadata: &[ProcInfo],
    strings: &'a [String],
) -> HashMap<&'a str, HashMap<&'a str, usize>> {
    let mut index: HashMap<&str, HashMap<&str, usize>> = HashMap::new();
    for (path, &proc) in procs {
        let split = path.rfind("/operator").filter(|&at| {
            let symbol = &path[at + 9..];
            !symbol.is_empty() && !symbol.chars().any(|c| c.is_alphanumeric() || c == '_')
        });
        let parts = split.map(|at| (&path[..at], &path[at + 1..]))
            .or_else(|| path.rsplit_once('/'));
        let Some((owner, name)) = parts else { continue };
        for owner in [Some(owner), owner.strip_suffix("/proc"), owner.strip_suffix("/verb")]
            .into_iter().flatten()
        {
            let row = index.entry(owner).or_default();
            row.entry(name).and_modify(|old| *old = (*old).max(proc)).or_insert(proc);
            // A dynamic call operand can contain the exact "set name" text.
            if let Some(display) = metadata.get(proc).and_then(|p| strings.get(p.name as usize))
                && !display.is_empty() && display != name
            {
                row.entry(display).and_modify(|old| *old = (*old).max(proc)).or_insert(proc);
            }
        }
    }
    index
}

/// DM's built-in procs, by the type that defines them. A call that reaches one of these
/// with no DM override and no rustyond implementation is a gap in rustyond, not the
/// `undefined proc` error dd.exe would raise for an unknown name.
const BUILTIN_PROCS: &[(&str, &[&str])] = &[
    ("/datum", &["New", "Del", "Topic", "Read", "Write"]),
    ("/atom", &[
        "Click", "DblClick", "MouseDown", "MouseDrag", "MouseDrop", "MouseEntered", "MouseExited",
        "MouseMove", "MouseUp", "MouseWheel", "Enter", "Entered", "Exit", "Exited", "Cross",
        "Crossed", "Uncross", "Uncrossed", "Stat",
    ]),
    ("/atom/movable", &["Move", "Bump"]),
    ("/mob", &["Login", "Logout"]),
    ("/client", &[
        "New", "Del", "Topic", "Move", "North", "South", "East", "West", "Northeast", "Northwest",
        "Southeast", "Southwest", "Center", "Click", "DblClick", "MouseDown", "MouseDrag",
        "MouseDrop", "MouseEntered", "MouseExited", "MouseMove", "MouseUp", "MouseWheel", "Stat",
        "Command", "Export", "Import", "AllowUpload", "CheckPassport", "GetAPI", "SetAPI",
        "IsByondMember", "MeasureText", "SendPage", "RenderIcon", "SoundQuery",
    ]),
    ("/world", &[
        "New", "Del", "Reboot", "Topic", "Export", "Import", "IsBanned", "IsSubscribed", "Error",
        "Profile", "GetConfig", "SetConfig", "OpenPort", "SetMedal", "GetMedal", "ClearMedal",
        "SetScores", "GetScores", "Tick", "AddCredits", "GetCredits", "PayCredits",
    ]),
    ("/list", &["Add", "Remove", "RemoveAll", "Find", "Copy", "Cut", "Insert", "Join", "Swap", "Splice"]),
    ("/savefile", &["ExportText", "ImportText", "Flush", "Lock", "Unlock"]),
    ("/regex", &["Find", "Replace"]),
    ("/icon", &[
        "Blend", "Crop", "DrawBox", "Flip", "GetPixel", "Height", "IconStates", "Insert",
        "MapColors", "Scale", "SetIntensity", "Shift", "SwapColor", "Turn", "Width",
    ]),
    ("/database", &["Close", "Error", "ErrorMsg", "Open"]),
    ("/database/query", &[
        "Add", "Close", "Columns", "Error", "ErrorMsg", "Execute", "GetColumn", "GetRowData",
        "NextRow", "Reset", "RowsAffected",
    ]),
    ("/matrix", &["Add", "Interpolate", "Invert", "Multiply", "Scale", "Subtract", "Translate", "Turn"]),
    ("/generator", &["Rand"]),
];

/// Built-ins whose default does nothing and returns null, so falling through is exact.
const NOOP_BUILTINS: &[(&str, &[&str])] = &[
    ("/datum", &["New", "Del", "Topic"]),
    ("/atom", &[
        "Click", "DblClick", "MouseDown", "MouseDrag", "MouseDrop", "MouseEntered", "MouseExited",
        "MouseMove", "MouseUp", "MouseWheel", "Entered", "Exited", "Crossed", "Uncrossed", "Stat",
        // The default removes the atom from the world; rustyond's deletion path
        // already clears those side tables, so `..()` from an override is a no-op.
        "Del",
    ]),
    ("/atom/movable", &["Bump"]),
    // The default `/world/New` does nothing a DM program can observe.
    ("/world", &["New", "Topic", "Tick", "Profile", "Error"]),
];

fn table_has(table: &[(&str, &[&str])], class_path: &str, name: &str) -> bool {
    table.iter().any(|(path, names)| *path == class_path && names.contains(&name))
}

/// The call depth past which dd.exe raises "Maximum recursion level reached" while
/// `world.loop_checks` is on: 201 frames below `/world/New` (tests/probes_diff/opfix).
const DD_RECURSION_LIMIT: usize = 200;
/// rustyond's own limit with loop checks off, bounded by the VM thread's stack.
const HARD_RECURSION_LIMIT: usize = 1000;

impl<'a> Vm<'a> {
    /// The classes `v` dispatches through, nearest first: an object's class chain, or
    /// the type itself for a type value.
    pub(crate) fn dispatch_classes(&self, v: Val) -> Option<usize> {
        if v.tag == 0x29 {
            self.heap().class_of(v.data).map(|class| class as usize)
        } else if matches!(v.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20) {
            Some(v.data as usize)
        } else {
            None
        }
    }

    fn class_chain(&self, start: Option<usize>) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(start, |&c| {
            self.world.class_parents.get(c).map(|&p| p as usize).filter(|&p| p != 0xFFFF && p < self.class_paths.len())
        }).take(64)
    }

    /// Look up a class var declaration's owning class, DMB global slot, and flags
    /// (`1` = static/global, `3` = const, `4` = tmp). Nearest class wins.
    pub(crate) fn class_var_decl(&self, class: usize, name: &str) -> Option<(usize, usize, u32)> {
        for owner in self.class_chain(Some(class)) {
            let table = *self.world.class_var_lists.get(owner)?;
            if table == 0xffff { continue }
            let declarations = self.lists.get(table as usize)?;
            for pair in declarations.chunks_exact(2) {
                let slot = pair[0] as usize;
                let field = self.var_names.get(slot).and_then(|&id| self.strings.get(id as usize));
                if field.is_some_and(|s| s == name) {
                    return Some((owner, slot, pair[1]));
                }
            }
        }
        None
    }

    /// Look up a class-static member's live global slot in the loaded DMB.
    /// An ordinary declaration on a nearer class shadows its parent's static.
    pub(crate) fn class_static_slot(&self, class: usize, name: &str) -> Option<usize> {
        self.class_var_decl(class, name).and_then(|(_, slot, flag)| (flag == 1).then_some(slot))
    }

    /// The proc or verb `name` (underscored) that `class` resolves, nearest class first.
    pub(crate) fn class_method(&self, class: usize, name: &str) -> Option<usize> {
        self.class_method_with_owner(class, name).map(|(_, proc)| proc)
    }

    pub(crate) fn class_method_with_owner(&self, class: usize, name: &str) -> Option<(usize, usize)> {
        let methods = self.method_index.get_or_init(|| MethodIndex::new(self));
        self.class_chain(Some(class)).find_map(|c| Some((c, methods.lookup(*methods.classes.get(c)?, name)?)))
    }

    /// Every step from a potential image class to its known base must inherit
    /// all methods. Compiled field initializers can execute arbitrary DM too.
    pub(crate) fn image_inherits_code(&self, class: usize, base: usize) -> bool {
        let methods = self.method_index.get_or_init(|| MethodIndex::new(self));
        for owner in self.class_chain(Some(class)) {
            if owner == base {
                return true;
            }
            if methods.classes[owner].is_some() || self.class_inits[owner] != 0xffff {
                return false;
            }
        }
        false
    }

    /// Deletions often retire a batch of one class. Cache inherited Del as well
    /// as the native-only case, using this DMB's immutable method index.
    pub(crate) fn destructor(&self, class: usize) -> Option<usize> {
        let index = self.method_index.get_or_init(|| MethodIndex::new(self));
        if let Some((owner, proc)) = index.last_destructor.get() && owner == class {
            return proc;
        }
        let proc = self.class_method(class, "Del");
        index.last_destructor.set(Some((class, proc)));
        proc
    }

    pub(super) fn dynamic_method(&self, name_id: u32, class: usize, name: &str) -> Option<usize> {
        let methods = self.method_index.get_or_init(|| MethodIndex::new(self));
        let slot = methods.dynamic_slot(name_id, class);
        if let Some((id, owner, resolved)) = slot.get() && id == name_id && owner == class {
            return resolved;
        }
        let resolved = self.class_method(class, name);
        slot.set(Some((name_id, class, resolved)));
        resolved
    }

    pub(super) fn static_method(&self, operand: usize, class: usize, name: &str) -> Option<usize> {
        let methods = self.method_index.get_or_init(|| MethodIndex::new(self));
        let Some(slot) = methods.static_calls.get(operand) else { return self.class_method(class, name) };
        if let Some(hit) = methods.static_hit(operand, class) { return hit.method; }
        let resolved = self.class_method(class, name);
        let entry = StaticCall { class, method: resolved, matrix_builtin: Self::matrix_method(name).is_some() };
        slot.set(Some(entry));
        methods.static_slot(operand, class).set(Some((operand, entry)));
        resolved
    }

    /// The type path dd.exe names in `undefined proc or verb <path>/<name>()`, and the
    /// built-in type roots to look the name up under.
    fn call_type_paths(&self, target: Val) -> Option<(String, Vec<String>)> {
        if target == WORLD {
            return Some((String::new(), vec!["/world".into()]));
        }
        if target.tag == 0x28 {
            return Some(("/list".into(), vec!["/list".into()]));
        }
        if target.tag != 0x29 {
            return None;
        }
        let class = self.dispatch_classes(target)?;
        let path = self.class_paths.get(class).cloned().unwrap_or_default();
        let mut roots: Vec<String> = self.class_chain(Some(class))
            .filter_map(|c| self.class_paths.get(c).cloned())
            .collect();
        roots.push("/datum".into());
        Some((path, roots))
    }

    /// call(receiver, selector) uses an empty method name for a selector that
    /// is neither text nor a proc reference. This is an ordinary runtime that
    /// unwinds to a surrounding try on both the positional and arglist paths.
    pub(super) fn missing_call_selector(&self, f: &Frame, target: Val) -> String {
        if target.tag == 0x06 {
            return "library call must use a constant library name or call_ext()".to_owned();
        }
        let prototype = match target {
            LIST_TYPE => Some("/list".to_owned()),
            Val { tag: 0x59, data } => self.class_paths.get(data as usize)
                .filter(|p| matches!(p.as_str(), "/alist" | "/vector")).cloned()
                .or_else(|| match target {
                    ALIST_TYPE => Some("/alist".to_owned()),
                    VECTOR_TYPE => Some("/vector".to_owned()),
                    _ => None,
                }),
            _ if target.tag == 0x24 => Some(builtin_type_path(target.data)
                .map(str::to_owned).unwrap_or_else(|| self.string_of(target.data))),
            _ if matches!(target.tag, 0x08..=0x0b | 0x20 | 0x26 | 0x3f)
                || (target.tag == 0x3b && target.data == 0) => Some(self.render_val(&target)),
            _ => None,
        };
        if let Some(path) = prototype {
            let mut chars = path.chars();
            let mut short: String = chars.by_ref().take(30).collect();
            if chars.next().is_some() { short.push_str("..."); }
            return format!("Cannot execute {short} ({path}).().");
        }
        let owner = match target.tag {
            _ if target == WORLD => String::new(),
            VEC_TAG | super::appearance::APPEARANCE => String::new(),
            super::icons::PIXELS => "/icon".to_owned(),
            0x28 => if self.lists().is_alist(target.data) { "/alist" } else { "/list" }.to_owned(),
            0x29 => {
                if let Some(builtin) = self.builtin_types.borrow().get(&target.data) {
                    if builtin.path == super::filters::FILTER_PATH { String::new() } else { builtin.path.clone() }
                } else if let Some(class) = self.dispatch_classes(target) {
                    self.class_paths.get(class).filter(|p| p.as_str() != "/image").cloned().unwrap_or_default()
                } else {
                    return "Cannot execute null.().".to_owned();
                }
            }
            _ => return format!("Cannot execute {}.().", self.describe_arg(f, target)),
        };
        format!("undefined proc or verb {owner}/().\n")
    }

    /// A call that found no DM proc and no rustyond built-in.
    fn unresolved_call(&self, f: &Frame, target: Val, name: &str, argv: &[Val], depth: usize) -> Result<Val, String> {
        if let Some(result) = self.savefile_datum_builtin(name, target, argv, f, depth) {
            return result;
        }
        if let Some(result) = self.client_builtin(name, target, argv, f, depth) {
            return result;
        }
        if let Some(result) = self.world_builtin(name, target, argv, f) {
            return result;
        }
        if let Some(result) = self.datum_builtin_del(name, target, f, depth) {
            return result;
        }
        if let Some(result) = self.matrix_builtin(f, target, name, argv) {
            return result;
        }
        if let Some(result) = self.vector_builtin(target, name, argv) {
            return result;
        }
        let Some((path, roots)) = self.call_type_paths(target) else {
            let description = self.describe_arg(f, target);
            // A method call on a bare typepath is a runtime error in DM: the
            // caller aborts and yields null, rather than the method silently
            // returning null. This is the `string_list(/datum/foo)` shape.
            if self.class_paths.get(target.data as usize).is_some()
                && matches!(target.tag, 0x08..=0x0B | 0x20 | 0x24 | 0x3E)
            {
                return Err(format!("Cannot execute {description}.{name}().\n"));
            }
            self.diagnose(f, format!("call to {name}() on unsupported value {description}"));
            return Ok(Val::null());
        };
        if roots.iter().any(|root| table_has(NOOP_BUILTINS, root, name)) {
            return Ok(Val::null());
        }
        if roots.iter().any(|root| table_has(BUILTIN_PROCS, root, name)) {
            let path = if path.is_empty() { "/world" } else { &path };
            self.diagnose(f, format!("unimplemented built-in proc {path}/{name}()"));
            return Ok(Val::null());
        }
        Err(format!("undefined proc or verb {path}/{name}().\n"))
    }

    /// `..()` found no DM parent, and rustyond has no built-in for it either.
    pub(crate) fn unresolved_parent_call(&self, f: &Frame, name: &str) {
        let Some((path, roots)) = self.call_type_paths(f.src) else { return };
        if !roots.iter().any(|root| table_has(NOOP_BUILTINS, root, name))
            && roots.iter().any(|root| table_has(BUILTIN_PROCS, root, name))
        {
            let path = if path.is_empty() { "/world" } else { &path };
            self.diagnose(f, format!("unimplemented built-in proc {path}/{name}() behind ..()"));
        }
    }

    pub(crate) fn world_proc(&self, name: &str) -> Option<usize> {
        // `/world/proc/Foo()` and `/world/Foo()` are both world procs. dd.exe
        // dispatches to the last definition in the DMB, regardless of which form
        // declared it: TG ships a null TGS stub first and the real override
        // second, while other DMBs do the reverse. The method index already
        // keeps the highest (latest) proc id for duplicate names.
        let methods = self.method_index.get_or_init(|| MethodIndex::new(self));
        methods.lookup(methods.world, name)
    }

    /// A user override of a built-in `/client` proc uses the built-in as its
    /// `..()` parent, even when `/datum` defines the same proc name.
    pub(crate) fn is_client_builtin(&self, name: &str) -> bool {
        table_has(BUILTIN_PROCS, "/client", name)
    }

    pub(crate) fn has_call(&self, target: Val, name: &str) -> bool {
        if target.tag == 0x28 {
            return matches!(name, "Join" | "Add" | "Remove" | "RemoveAll" | "Find" | "Copy" | "Cut" | "Insert" | "Swap" | "Splice");
        }
        if target == WORLD {
            return self.world_proc(name).is_some();
        }
        if target.tag != 0x29 {
            return false;
        }
        self.dispatch_classes(target).is_some_and(|class| self.class_method(class, name).is_some())
    }

    pub(crate) fn parent_proc(&self, current: usize, name: &str) -> Option<usize> {
        if let Some(previous) = self.previous_proc.get(current).copied().flatten() {
            return Some(previous);
        }
        let rows = self.parent_methods.get_or_init(|| {
            (0..self.procs.len()).map(|_| std::cell::OnceCell::new()).collect()
        });
        *rows.get(current)?.get_or_init(|| {
            let class = *self.proc_class.get(current)?;
            if self.class_is_client(class) && self.is_client_builtin(name) {
                return None;
            }
            let suffix = self.proc_suffix.get(current).map_or("", String::as_str);
            let segment = suffix.trim_start_matches('/');
            let mut parent = *self.world.class_parents.get(class as usize)?;
            while parent != 0xffff {
                let path = self.class_paths.get(parent as usize)?;
                if let Some(&proc) = self.proc_index.get(&format!("{path}{suffix}"))
                    .or_else(|| self.proc_index.get(&format!("{path}/proc/{segment}")))
                {
                    return Some(proc);
                }
                parent = *self.world.class_parents.get(parent as usize)?;
            }
            None
        })
    }

    pub(crate) fn find_new_proc(&self, class_id: u32) -> Option<usize> {
        let constructors = self.constructors.get_or_init(|| {
            (0..self.class_paths.len()).map(|_| std::cell::OnceCell::new()).collect()
        });
        *constructors.get(class_id as usize)?.get_or_init(|| self.resolve_new_proc(class_id))
    }

    fn resolve_new_proc(&self, class_id: u32) -> Option<usize> {
        let mut class = class_id as usize;
        for _ in 0..64 {
            let path = self.class_paths.get(class)?;
            if !path.is_empty() {
                let callback = format!("{path}/New");
                let explicit = format!("{path}/proc/New");
                if let Some(proc) = self.proc_index.get(&callback).or_else(|| self.proc_index.get(&explicit)) {
                    return Some(*proc);
                }
            }
            class = *self.world.class_parents.get(class)? as usize;
        }
        None
    }

    pub(crate) fn invoke(&self, mut var: Var, argv: CallArgs, f: &Frame, depth: usize, arglist: Option<Val>, receiver: Option<Val>) -> Result<Val, String> {
        let _caller = super::refcount::ActiveFrame::enter(&self.exec, f);
        if self.debug.mi {
            if let Some(pp) = self.proc_paths.get(self.exec.cur_proc.get()) {
                if pp.ends_with("/proc/init_subsystem") {
                    let a0 = f.argument(0);
                    let cls = if a0.tag == 0x29 {
                        self.heap().class_of(a0.data)
                            .and_then(|class| self.class_paths.get(class as usize).cloned())
                            .unwrap_or_default()
                    } else { format!("argtag0x{:x}", a0.tag) };
                    eprintln!("[initsub] ss={} now={}", cls, self.now.get());
                }
            }
            if let Var::DynamicProc(nid) | Var::Field(nid) = &var {
                let nm = self.string_of(*nid);
                if nm == "Initialize" && f.cache.get().tag == 0x29 {
                    let cls = self.heap().class_of(f.cache.get().data)
                        .and_then(|class| self.class_paths.get(class as usize).cloned())
                        .unwrap_or_default();
                    if cls.contains("/subsystem/") {
                        eprintln!("[ssinit] {} now={}", cls, self.now.get());
                    }
                }
            }
        }

        // A bare method operand reuses the receiver register. Even f() names src
        // via SetCache, unless the compiler already has src in that register.
        let mut target = receiver.unwrap_or_else(|| f.cache.get());
        while let Var::SetCache(lhs, rhs) = var {
            let t = self.read_var(f, &lhs)?;
            f.set_cache(t);
            target = t;
            var = *rhs;
        }
        self.check_gc_read(f, target);
        let target_class = (target.tag == 0x29).then(|| self.heap().class_of(target.data)).flatten();
        if let Some(class) = target_class
            && !self.debug.dynamic
            && let Some(methods) = self.method_index.get()
            && let Some(proc) = methods.cached_call(&var, class as usize)
        {
            return self.invoke_resolved(proc, target, argv, arglist, f, depth);
        }
        let method = match &var {
            Var::StaticProc(id) => self.proc_paths.get(*id as usize).and_then(|p| p.rsplit('/').next()).map(Cow::Borrowed),
            Var::DynamicProc(id) | Var::Field(id) => Some(self.string_text(*id)),
            _ => None,
        };
        if matches!(target.tag, 0x00 | 0x06 | 0x2A) || (target.tag == 0x29 && target_class.is_none()) {
            let name = method.unwrap_or_default();
            let receiver_desc = if target.tag == 0x29 {
                Cow::Borrowed("null")
            } else {
                Cow::Owned(self.describe_arg(f, target))
            };
            return Err(format!("Cannot execute {receiver_desc}.{name}()."));
        }
        // Native fallbacks consume only the positional sequence. DM methods bind
        // named arguments after virtual dispatch selects the actual declaration.
        let positions = std::cell::OnceCell::new();
        let native_args = || -> &[Val] {
            match arglist {
                Some(list) => positions.get_or_init(|| self.positional_items(list)),
                None => &argv,
            }
        };
        let resolved = match var {
            Var::StaticProc(id) => {
                // stddef.dm defines /matrix/proc/Scale and friends as thin wrappers
                // over BYOND internals. Handle them before the DMB body so the
                // matrix procs keep their documented in-place semantics.
                if let Some(name) = &method
                    && let Some(result) = self.matrix_builtin(f, target, name, native_args())
                {
                    return result;
                }
                // DM proc calls are virtual: the operand names the proc as resolved at
                // compile time, but the runtime src class may override it.
                let mut resolved = id as usize;
                if let Some(name) = &method {
                    if target.tag == 0x28
                        && let Some(result) = self.builtin_call(name, target, native_args(), f)
                    {
                        return result;
                    }
                    if !name.is_empty()
                        && let Some(class) = self.dispatch_classes(target)
                        && let Some(i) = self.static_method(id as usize, class, name)
                    {
                        resolved = i;
                    }
                }
                resolved
            }
            Var::DynamicProc(name_id) | Var::Field(name_id) => {
                let cname = method.as_deref().unwrap_or_default();
                // A list method called on a bare typepath is a runtime error even
                // when the receiver came through a `list/...` parameter. dd.exe
                // never wraps the typepath, and there is no /list/proc to dispatch.
                if matches!(cname, "Join" | "Add" | "Remove" | "RemoveAll" | "Find"
                    | "Copy" | "Cut" | "Insert" | "Swap" | "Splice")
                    && matches!(target.tag, 0x08 | 0x09 | 0x0A | 0x0B | 0x20 | 0x3E)
                {
                    return Err(format!(
                        "Cannot execute {}.{}().",
                        self.describe_arg(f, target),
                        cname
                    ));
                }
                // dmb stores the display name (spaces) while proc paths use underscores.
                let cname_path = method_path(cname);
                if self.debug.dynamic && self.sleep_seen.get() < 20 {
                    self.sleep_seen.set(self.sleep_seen.get() + 1);
                    eprintln!("[dyn] id={} name={:?} target_tag=0x{:x}", name_id, cname, target.tag);
                }
                let mut found = if cname.starts_with('/') {
                    self.proc_index.get(cname).copied()
                } else {
                    None
                };
                if found.is_none() {
                    if target == WORLD {
                        found = self.world_proc(cname);
                    } else if let Some(class) = (target.tag == 0x29).then(|| self.dispatch_classes(target)).flatten() {
                        found = self.dynamic_method(name_id, class, cname);
                    }
                }
                if found.is_none() {
                    if let Some(res) = self.atom_builtin(&cname_path, target, native_args(), f, depth) {
                        return res;
                    }
                    // native/builtin methods (list.Join, list.Copy, ...) take priority
                    if let Some(res) = self.builtin_call(cname, target, native_args(), f) {
                        return res;
                    }
                    // global proc referenced by bare name
                    let global = format!("/proc/{cname}");
                    if let Some(i) = self.proc_index.get(&global) {
                        found = Some(*i);
                    }
                }
                let Some(index) = found else {
                    if let Some(result) = self.builtin_call(cname, target, native_args(), f) {
                        return result;
                    }
                    return self.unresolved_call(f, target, &cname_path, native_args(), depth);
                };
                index
            }
            _ => return self.unresolved_call(f, target, "", native_args(), depth),
        };
        self.invoke_resolved(resolved, target, argv, arglist, f, depth)
    }

    fn invoke_resolved(&self, resolved: usize, target: Val, argv: CallArgs, arglist: Option<Val>, f: &Frame, depth: usize) -> Result<Val, String> {
        let args = match arglist {
            Some(list) => self.bind_frame_args(resolved, list, f)?,
            None => argv,
        };
        // invoke already holds the caller guard and checked this receiver.
        let result = self.call_as_program(resolved, args, depth + 1, target, f.usr, None, None)?;
        Ok(if self.exec.suspended.get() { Val::null() } else { result })
    }

    /// `replacetext()` and its Ex/_char forms on plain text. Start and End are 1-based
    /// positions in bytes (or characters for `_char`); End is exclusive, 0 means the
    /// end of the text, and a negative Start or End counts back from it
    /// (`replacetext("abcb", "b", "X", 1, -1)` is "aXcb"). An empty needle inserts the
    /// replacement between units ("abc" -> "a-b-c"). tests/probes_diff/lowprio.
    pub(crate) fn replace_text_impl(
        &self,
        hay: &str,
        needle: &str,
        repl: &str,
        start: i64,
        end: i64,
        ci: bool,
        chars: bool,
    ) -> String {
        let bytes = hay.as_bytes();
        // Byte offset of every unit boundary, the end included.
        let bounds: Vec<usize> = if chars {
            hay.char_indices().map(|(i, _)| i).chain(std::iter::once(bytes.len())).collect()
        } else {
            (0..=bytes.len()).collect()
        };
        let n = bounds.len() as i64 - 1;
        let position = |p: i64, default: i64| -> i64 {
            let p = if p == 0 { default } else if p < 0 { n + 1 + p } else { p };
            p.clamp(1, n + 1)
        };
        let (lo, hi) = (position(start, 1), position(end, n + 1));
        // An empty needle inserts the replacement before each unit k with
        // max(Start, 2) <= k <= min(End, len): never before the first unit or after the
        // last (dd.exe: replacetext("ABCDEF", null, "G", 1, 2) is "AGBCDEF").
        if needle.is_empty() {
            let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
            for (k, w) in bounds.windows(2).enumerate() {
                let k = k as i64 + 1;
                if k >= lo.max(2) && k <= hi.min(n) {
                    out.extend_from_slice(repl.as_bytes());
                }
                out.extend_from_slice(&bytes[w[0]..w[1]]);
            }
            return String::from_utf8_lossy(&out).into_owned();
        }
        if lo >= hi {
            return hay.to_string();
        }
        let (lo, hi) = (bounds[(lo - 1) as usize], bounds[(hi - 1) as usize]);
        let needle = needle.as_bytes();
        let fold = |b: u8| if ci { b.to_ascii_lowercase() } else { b };
        let mut out: Vec<u8> = bytes[..lo].to_vec();
        {
            let mut i = lo;
            while i < hi {
                if i + needle.len() <= hi && needle.iter().enumerate().all(|(k, b)| fold(bytes[i + k]) == fold(*b)) {
                    out.extend_from_slice(repl.as_bytes());
                    i += needle.len();
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
        }
        out.extend_from_slice(&bytes[hi..]);
        String::from_utf8_lossy(&out).into_owned()
    }

    pub(crate) fn call(&self, idx: usize, args: Vec<Val>, depth: usize, src: Val) -> Result<Val, String> {
        self.call_as(idx, args, depth, src, Val::null())
    }

    pub(crate) fn call_frame_nowait(&self, idx: usize, args: Vec<Val>, depth: usize, src: Val, f: &Frame) -> Result<Val, String> {
        let _caller = super::refcount::ActiveFrame::enter(&self.exec, f);
        self.call_as_waitfor(idx, args, depth, src, f.usr, Some(false))
    }

    /// A proc call made from inside `f`. DM's `usr` is the user who started the
    /// current call chain and stays set through nested calls.
    pub(crate) fn call_frame(
        &self,
        idx: usize,
        args: Vec<Val>,
        depth: usize,
        src: Val,
        f: &Frame,
    ) -> Result<Val, String> {
        self.call_frame_args(idx, args.into(), depth, src, f)
    }

    pub(crate) fn call_frame_args(&self, idx: usize, args: CallArgs, depth: usize, src: Val, f: &Frame) -> Result<Val, String> {
        self.check_gc_read(f, src);
        let _caller = super::refcount::ActiveFrame::enter(&self.exec, f);
        self.call_as_program(idx, args, depth, src, f.usr, None, None)
    }

    pub(crate) fn call_as(&self, idx: usize, args: Vec<Val>, depth: usize, src: Val, usr: Val) -> Result<Val, String> {
        self.call_as_waitfor(idx, args, depth, src, usr, None)
    }

    fn call_as_waitfor(&self, idx: usize, args: Vec<Val>, depth: usize, src: Val, usr: Val, wait_override: Option<bool>) -> Result<Val, String> {
        self.call_as_program(idx, args.into(), depth, src, usr, wait_override, None)
    }

    /// These entire procedures have no stores, nested calls, debug markers or
    /// suspension points. A scalar result needs no released-reference check.
    /// Observers that inspect a live frame continue through the interpreter.
    fn scalar_leaf_return(&self, idx: usize, code: &[u32], args: &[Val], src: Val, usr: Val) -> Option<Val> {
        use crate::bytecode::AM_ARG;
        let result = match code {
            [0x00] => Val::null(),
            [0x50, value, 0x12, 0x00] => Val::num(*value as i32 as f32),
            [0x33, AM_ARG, slot, 0x12, 0x00] => {
                let value = args.get(*slot as usize).copied().unwrap_or_else(Val::null);
                if !matches!(value.tag, 0x00 | 0x06 | 0x2a) { return None; }
                value
            }
            _ => return None,
        };
        if self.debug.profile || self.world.dm_profile.running.get() || self.debug.profile_ops || self.debug.mi
            || self.boot_audit.is_some() || self.world.region_profile.is_some()
            || self.native_sample_proc == Some(idx) || self.predecode.enabled()
            || self.exec.extra_return.get() || crate::profiler::active()
        { return None; }
        if !self.world.ref_counts.borrow_mut().release_leaf_roots(args, src, usr) { return None; }
        #[cfg(feature = "vm-counters")]
        {
            crate::vm_counters::instruction(code[0]);
            if code[0] != 0x00 { crate::vm_counters::instruction(0x12); }
        }
        Some(result)
    }

    pub(crate) fn call_as_program(&self, idx: usize, args: CallArgs, depth: usize, src: Val, usr: Val, wait_override: Option<bool>, program: Option<&[u32]>) -> Result<Val, String> {
        self.call_as_program_inner(idx, args, depth, src, usr, wait_override, program, false)
    }

    /// Only this host invocation needs the outer frame's error in serve mode.
    /// Nested calls (including world/Error) keep the usual return-dot semantics.
    pub(crate) fn call_isbanned_checked(&self, idx: usize, args: Vec<Val>) -> Result<Val, String> {
        self.call_as_program_inner(idx, args.into(), 0, super::WORLD, Val::null(), None, None, true)
    }

    fn call_as_program_inner(&self, idx: usize, args: CallArgs, depth: usize, src: Val, usr: Val, wait_override: Option<bool>, program: Option<&[u32]>, return_error: bool) -> Result<Val, String> {
        if depth > DD_RECURSION_LIMIT {
            // dd.exe's safety check, which `world.loop_checks = 0` turns off. Past that
            // rustyond still stops at its own (stack-bound) limit.
            if self.loop_checks_on() {
                return Err("Maximum recursion level reached (perhaps there is an infinite loop)\n\
                    To avoid this safety check, set world.loop_checks=0.".into());
            }
            if depth > HARD_RECURSION_LIMIT {
                return Err(format!("[rustyond] call depth limit {HARD_RECURSION_LIMIT} reached"));
            }
        }
        let _site = self.exec.track_proc(idx);
        // A Byondapi proc call (runtime/byondapi.rs) is waitfor=0.
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::proc(&self.exec, self.proc_paths.get(idx).map_or("", String::as_str), self.now.get());
        let api_call = self.exec.nowait.replace(false);
        let p = self.procs.get(idx).ok_or_else(|| format!("bad proc {idx}"))?;
        let _profile = self.round_profile.as_ref().map(|p| p.enter(self, idx, &args, false));
        let _slow = crate::slow_tick::enter(idx);
        let waitfor = wait_override.unwrap_or(!api_call && p.waitfor);
        self.exec.suspended.set(false);
        self.proc_calls.set(self.proc_calls.get() + 1);
        vm_count!(proc_calls);
        if self.boot_progress.is_some() {
            if p.boot == super::progress::BootProc::ShipLoader && let Some(value) = self.diagnose_skip_ship(p.boot) {
                return Ok(value);
            }
            if self.proc_calls.get() % 8192 == 0 {
                self.boot_progress("proc", false, None);
            }
        }
        if self.boot_audit.is_some() && let Some(pp) = self.proc_paths.get(idx) {
            self.audit_call(pp, src, &args);
            self.audit_subsystem_init(idx, src, &args, None);
        }
        let code = program.unwrap_or(self.lists.get(p.code).ok_or_else(|| format!("bad code list {}", p.code))?);
        if code.len() <= 5 && p.boot == super::progress::BootProc::Other
            && let Some(result) = self.scalar_leaf_return(idx, code, &args, src, usr)
        {
            return Ok(result);
        }
        let prev_proc = self.exec.cur_proc.get();
        self.exec.cur_proc.set(idx);
        if p.boot == super::progress::BootProc::Genesis { self.genesis_seen.set(true); }
        #[cfg(native_sampling)]
        if p.boot == super::progress::BootProc::MasterInit && self.master_completed.get().is_none() {
            super::native_samples::init(true);
        }
        let nlocals = self.lists.get(p.locals).map(|v| v.len()).unwrap_or(0);
        let nargs = self.lists.get(p.args).map_or(0, |v| v.len() / 4);
        let mut buffers = self.exec.call_buffers.borrow_mut().pop().unwrap_or_default();
        buffers.prepare(args, nargs, nlocals);
        let CallBuffers { args, locals, mut stack } = buffers;
        vm_count!(proc_frames);
        let mut f = Frame {
            profile_wall: Cell::new(None),
            profile_fresh: Cell::new(true),
            detached_spawn: false,
            proc_index: idx,
            proc_ref: std::cell::RefCell::new(None),
            world: self.world.clone(),
            args,
            args_list: Cell::new(None),
            locals,
            src,
            usr,
            dot: Val::null(),
            aug_rhs: Val::null(),
            cache: Cell::new(Val::null()),
            cache_key: Cell::new(Val::null()),
            flag: false,
            iters: Vec::new(),
            saved_iters: Vec::new(),
            tries: Vec::new(),
            error_reported: false,
            dbg_file: super::errors::NO_FILE,
            dbg_line: 0,
            loop_slice: LoopSlice::new(
                p.is_background(),
                self.world.ticker.loop_budget,
            ),
        };
        self.exec.call_stack.borrow_mut().push(idx);
        self.exec.trace.borrow_mut().push(super::errors::TraceFrame::of(idx, &f));
        if p.boot == super::progress::BootProc::InitSubsystem && self.boot_progress.is_some() {
            self.boot_progress("subsystem_init", true, None);
        }
        if p.boot.reports_ship() { self.report_boot_ship(idx, &f, None); }
        if self.boot_audit.is_some() { self.audit_reagent_lookup(idx, &f); }
        // Zero transitions produced by this frame are tagged with it, so a
        // nested safe point cannot reclaim a value still on this frame's
        // operand stack. Nested calls install their own frame and restore ours.
        let _current_frame = super::refcount::CurrentFrame::enter(&self.exec, &f);
        let zero_seq_at_entry = self.world.ref_counts.borrow().candidate_seq();
        let out = self.exec(code, &mut f, depth, &mut stack, 0);
        let returned = match &out {
            Ok(Outcome::Done(value)) => Some(*value),
            Err(_) if f.error_reported && ((self.serve && !return_error) || depth != 0) => Some(f.dot),
            _ => None,
        };
        self.exec.call_stack.borrow_mut().pop();
        self.exec.trace.borrow_mut().pop();
        self.exec.cur_proc.set(prev_proc);
        self.release_call_frame(&f, returned, zero_seq_at_entry);
        let result = match out {
            Ok(Outcome::Done(v)) => {
                if p.boot.reports_ship() { self.report_boot_ship(idx, &f, Some(v)); }
                if self.boot_audit.is_some() {
                    if !f.detached_spawn {
                        self.audit_subsystem_init(idx, f.src, &f.args, Some(true));
                    }
                    self.audit_initializer_outcome(idx, "returned");
                }
                // `Master.Initialize()` may be spawned with `set waitfor = 0`: the
                // frame is detached from its caller, but its own completion still
                // means the MC is ready. Completion tracking is independent of
                // whether the caller waits for this proc.
                if p.boot == super::progress::BootProc::MasterInit { self.record_completion(idx); }
                // The first return after a Byondapi await also ends the caller.
                if self.exec.extra_return.replace(false) {
                    return Err(super::byondapi::EXTRA_RETURN_MARK.into());
                }
                Ok(v)
            }
            Ok(Outcome::Yielded) => {
                // A non-waiting proc runs inline until its first yield. Its
                // continuation is already queued, and its caller receives dot.
                self.exec.suspended.set(waitfor);
                Ok(if waitfor { Val::null() } else { f.dot })
            }
            // This proc's callee was that first return: it ends here with its `.`.
            Err(e) if super::byondapi::is_extra_return(&e) => Ok(f.dot),
            // A caller up the chain has an open `try`: unwind to it unreported.
            Err(e) if self.exec.open_tries.get() > 0 => Err(e),
            Err(e) => {
                if !f.error_reported {
                    self.report_frame_error(idx, &f, &e);
                }
                if (self.serve && !return_error) || depth != 0 {
                    Ok(f.dot)
                } else {
                    Err(e)
                }
            }
        };
        // Parked frames and their stacks already have independent snapshots.
        // Limit idle capacity after unusually large or deeply recursive calls.
        if stack.capacity() <= 256 && f.locals.capacity() <= 256 && f.args.capacity() <= 256
            && let Some(args) = std::rc::Rc::get_mut(&mut f.args)
        {
            let mut buffers = self.exec.call_buffers.borrow_mut();
            if buffers.len() < 64 {
                args.clear();
                stack.clear();
                f.locals.clear();
                buffers.push(CallBuffers { args: f.args, locals: f.locals, stack });
            }
        }
        result
    }

}

#[cfg(test)]
mod method_index_tests {
    use super::*;

    #[test]
    fn method_path_borrows_compiled_names_and_normalizes_display_names() {
        assert!(matches!(method_path("Initialize"), Cow::Borrowed("Initialize")));
        assert_eq!(method_path("Set  Name"), "Set__Name");
    }

    #[test]
    fn index_matches_exact_path_lookup_and_namespace_precedence() {
        let procs: HashMap<String, usize> = [
            ("/base/ping", 9), ("/base/proc/ping", 2),
            ("/base/verb/ping", 7), ("/base/proc/other", 4),
            ("/proc/global", 5), ("/base/proc/proc/deep", 11),
            ("/base/child/proc/ping", 1),
            ("/base/proc/operator/", 12), ("/base/proc/operator/=", 13),
            ("/operator/New", 14),
        ].into_iter().map(|(path, id)| (path.to_owned(), id)).collect();
        let index = index_class_methods(&procs, &[], &[]);
        for class in ["", "/base", "/base/proc", "/base/verb", "/base/child", "/operator", "/absent"] {
            for name in ["ping", "other", "deep", "global", "absent", "operator/", "operator/=", "New"] {
                let expected = [format!("{class}/proc/{name}"),
                    format!("{class}/verb/{name}"), format!("{class}/{name}")]
                    .iter().filter_map(|path| procs.get(path).copied()).max();
                assert_eq!(index.get(class).and_then(|names| names.get(name)).copied(),
                    expected, "{class}/{name}");
            }
        }
    }
}
