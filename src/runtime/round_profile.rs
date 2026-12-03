//! Optional per-phase wall-time accounting. Switching the active proc at every invocation
//! and resume splits even an already-running caller correctly across a capture marker.
use super::errors::{NO_FILE, TraceFrame};
use super::state::{Val, Vm};
use serde_json::json;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(feature = "opcode-sampling")]
mod opcode_samples;

#[derive(Copy, Clone, Default)]
struct Stat {
    calls: u64,
    resumes: u64,
    elapsed: Duration,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Role {
    #[default]
    Other,
    Begin,
    End,
    Register,
    RegisterMany,
    Unregister,
    Send,
}

impl Role {
    fn from_path(path: &str) -> Self {
        match path {
            "/proc/rdprof_begin_sample" => Self::Begin,
            "/proc/rdprof_end_sample" => Self::End,
            "/datum/proc/RegisterSignal" => Self::Register,
            "/datum/proc/RegisterSignals" => Self::RegisterMany,
            "/datum/proc/UnregisterSignal" => Self::Unregister,
            "/datum/proc/_SendSignal" => Self::Send,
            _ => Self::Other,
        }
    }
}

#[derive(Hash, Eq, PartialEq, Ord, PartialOrd, Copy, Clone)]
struct Site {
    proc: usize,
    file: u32,
    line: u32,
}

impl Site {
    fn of(frame: Option<&TraceFrame>) -> Self {
        frame.map_or(
            Self {
                proc: usize::MAX,
                file: NO_FILE,
                line: 0,
            },
            |frame| Self {
                proc: frame.proc,
                file: frame.file,
                line: frame.line,
            },
        )
    }
}

#[derive(Hash, Eq, PartialEq, Ord, PartialOrd)]
struct Signal {
    proc: usize,
    caller: Site,
    origin: Site,
    list_arg: bool,
    tag: u8,
    name: u32,
}

struct Counts {
    stats: Vec<Stat>,
    signals: HashMap<Signal, u64>,
    active: Option<usize>,
    since: Instant,
    phase: &'static str,
}

impl Counts {
    fn charge(&mut self, at: Instant) {
        if let Some(proc) = self.active {
            self.stats[proc].elapsed += at.duration_since(self.since);
        }
        self.since = at;
    }
}

pub(crate) struct RoundProfile {
    #[cfg(feature = "opcode-sampling")]
    pub(super) sampler: opcode_samples::Sampler,
    roles: Vec<Role>,
    counts: RefCell<Counts>,
    output: RefCell<BufWriter<File>>,
}

pub(crate) struct Scope<'a> {
    #[cfg(feature = "opcode-sampling")]
    _site: opcode_samples::SiteScope<'a>,
    profile: &'a RoundProfile,
    previous: Option<usize>,
}

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        let mut counts = self.profile.counts.borrow_mut();
        counts.charge(Instant::now());
        counts.active = self.previous;
    }
}

impl RoundProfile {
    pub(crate) fn from_env(paths: &[String]) -> Option<Box<Self>> {
        let path = std::env::var_os("RUSTYOND_ROUND_PROFILE")?;
        let profile = Self::open(Path::new(&path), paths)
            .unwrap_or_else(|e| panic!("cannot open RUSTYOND_ROUND_PROFILE {path:?}: {e}"));
        Some(Box::new(profile))
    }

    fn open(path: &Path, paths: &[String]) -> std::io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        Ok(Self {
            #[cfg(feature = "opcode-sampling")]
            sampler: Default::default(),
            roles: paths.iter().map(|s| Role::from_path(s)).collect(),
            counts: RefCell::new(Counts {
                stats: vec![Stat::default(); paths.len() + 1],
                signals: HashMap::new(),
                active: None,
                since: Instant::now(),
                phase: "setup",
            }),
            output: RefCell::new(BufWriter::new(File::create(path)?)),
        })
    }

    pub(crate) fn enter(&self, vm: &Vm<'_>, proc: usize, args: &[Val], resumed: bool) -> Scope<'_> {
        let mut counts = self.counts.borrow_mut();
        counts.charge(Instant::now());
        // A continuation of a native synthetic frame has no DMB proc index.
        let proc = proc.min(self.roles.len());
        #[cfg(feature = "opcode-sampling")]
        let site = self.sampler.frame(proc);
        let previous = counts.active.replace(proc);
        if resumed {
            counts.stats[proc].resumes += 1;
        } else {
            let role = self.roles.get(proc).copied().unwrap_or_default();
            match role {
                Role::Begin | Role::End => {
                    self.flush(vm, &mut counts);
                    #[cfg(feature = "opcode-sampling")]
                    if role == Role::Begin { self.sampler.start(); }
                    counts.phase = if role == Role::Begin {
                        "workload"
                    } else {
                        "tail"
                    };
                    counts.since = Instant::now();
                }
                Role::Register | Role::Unregister | Role::Send => {
                    let arg = args
                        .get(usize::from(role != Role::Send))
                        .copied()
                        .unwrap_or_else(Val::null);
                    self.signal(vm, &mut counts, proc, arg);
                    counts.since = Instant::now();
                }
                _ => {}
            }
            counts.stats[proc].calls += 1;
        }
        Scope {
            #[cfg(feature = "opcode-sampling")]
            _site: site,
            profile: self,
            previous,
        }
    }

    fn signal(&self, vm: &Vm<'_>, counts: &mut Counts, proc: usize, arg: Val) {
        let trace = vm.exec.trace.borrow();
        let caller = Site::of(trace.last());
        // Preserve the user's call site as well as the inner loop in RegisterSignals.
        let origin = Site::of(trace.iter().rev().find(|f| {
            !matches!(
                self.roles.get(f.proc),
                Some(Role::RegisterMany | Role::Register)
            )
        }));
        let mut record = |value: Val| {
            let key = Signal {
                proc,
                caller,
                origin,
                list_arg: arg.tag == 0x28,
                tag: value.tag,
                name: if value.tag == 0x06 { value.data } else { 0 },
            };
            *counts.signals.entry(key).or_default() += 1;
        };
        if arg.tag == 0x28 {
            for value in vm.standalone_frame(Val::null(), 0).list_keys(arg.data) {
                record(value);
            }
        } else {
            record(arg);
        }
    }

    fn flush(&self, vm: &Vm<'_>, counts: &mut Counts) {
        #[cfg(feature = "opcode-sampling")]
        let samples = self.sampler.finish();
        let path = |proc| vm.proc_paths.get(proc).map_or("<native>", String::as_str);
        let site = |s: Site| {
            json!({
                "proc": path(s.proc), "file": (s.file != NO_FILE).then(|| vm.string_of(s.file)), "line": s.line
            })
        };
        let procs: Vec<_> = counts
            .stats
            .iter()
            .enumerate()
            .filter(|(_, s)| s.calls != 0 || s.resumes != 0 || !s.elapsed.is_zero())
            .map(|(id, s)| {
                json!({"proc": path(id), "id": id, "calls": s.calls,
                "resumes": s.resumes, "self_us": s.elapsed.as_secs_f64() * 1e6})
            })
            .collect();
        let mut signals: Vec<_> = counts.signals.drain().collect();
        signals.sort_unstable_by(|(a, na), (b, nb)| nb.cmp(na).then_with(|| a.cmp(b)));
        let signals: Vec<_> = signals.into_iter().map(|(s, n)| json!({
            "proc": path(s.proc), "caller": site(s.caller), "origin": site(s.origin),
            "signal": if s.tag == 0x06 { vm.string_of(s.name) } else { format!("<tag 0x{:02x}>", s.tag) },
            "list_arg": s.list_arg, "n": n
        })).collect();
        let mut out = self.output.borrow_mut();
        let row = json!({"phase": counts.phase, "tick": vm.now.get(), "procs": procs, "signals": signals,
            "signal_fast_total": vm.signal_dispatch.as_ref().map_or(0, |s| s.count()),
            "registration_fast_total": vm.signal_registration.as_ref().map_or(0, |s| s.count())});
        #[cfg(feature = "opcode-sampling")]
        let row = {
            let mut row = row;
            row["opcode_samples"] = json!(samples);
            row
        };
        serde_json::to_writer(&mut *out, &row).expect("write RUSTYOND_ROUND_PROFILE");
        writeln!(out)
            .and_then(|()| out.flush())
            .expect("flush RUSTYOND_ROUND_PROFILE");
        counts.stats.fill(Stat::default());
    }

    pub(crate) fn finish(&self, vm: &Vm<'_>) {
        let mut counts = self.counts.borrow_mut();
        counts.charge(Instant::now());
        self.flush(vm, &mut counts);
    }
}

#[cfg(test)]
#[test]
fn capture_keeps_scalar_calls_sleep_resumes_and_list_signals_separate() {
    use super::state::CallArgs;
    use serde_json::Value;

    let path = std::env::temp_dir().join(format!("round-profile-{}.ndjson", std::process::id()));
    super::with_test_vm(|vm| {
        let _bound = vm.exec.bind_world(&vm.world);
        let mut profile = RoundProfile::open(&path, vm.proc_paths).unwrap();
        profile.roles = vec![Role::Begin, Role::Register, Role::End, Role::Other];
        vm.round_profile = Some(Box::new(profile));
        let invoke = |proc, args: &[Val], words: &[u32]| {
            vm.call_as_program(
                proc,
                CallArgs::from_slice(args),
                0,
                Val::null(),
                Val::null(),
                None,
                Some(words),
            )
            .unwrap();
        };
        invoke(3, &[], &[0]);
        invoke(0, &[], &[0]);
        let frame = vm.standalone_frame(Val::null(), 0);
        let name = Val {
            tag: 0x06,
            data: vm.alloc_string("moved".into()),
        };
        let signals = Val {
            tag: 0x28,
            data: frame.push_list(vec![name, name]),
        };
        invoke(1, &[Val::null(), signals], &[0x50, 1, 0x24, 0]);
        vm.now.set(10);
        vm.drain();
        invoke(2, &[], &[0]);
    });
    let contents = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    let rows: Vec<Value> = contents
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["phase"], "setup");
    assert_eq!(rows[0]["procs"][0]["id"], 3);
    assert_eq!(rows[0]["procs"][0]["calls"], 1);
    assert_eq!(rows[1]["phase"], "workload");
    let signal = rows[1]["procs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == 1)
        .unwrap();
    assert_eq!(signal["calls"], 1);
    assert_eq!(signal["resumes"], 1);
    assert!(signal["self_us"].as_f64().unwrap() > 0.0);
    assert_eq!(rows[1]["signals"][0]["signal"], "moved");
    assert_eq!(rows[1]["signals"][0]["list_arg"], true);
    assert_eq!(rows[1]["signals"][0]["n"], 2);
    assert_eq!(rows[2]["phase"], "tail");
}
