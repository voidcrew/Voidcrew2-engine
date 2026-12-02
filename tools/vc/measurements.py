"""Private workers called by verify.py inside the corresponding heavy-job lease."""
import ctypes
from ctypes import wintypes
import hashlib
import json
from pathlib import Path
import re
import statistics
import subprocess
import sys
import time

BENCHES = ("fieldwalk", "methodlookup", "listcorners")
ROOT = Path(__file__).resolve().parents[2]
HIDDEN = dict(creationflags=subprocess.CREATE_NO_WINDOW, stdin=subprocess.DEVNULL)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def kill_children_on_exit():
    # A gate may be waiting, executing a compiler, or parenting a world on Ctrl+C.
    # Keep a single non-inheritable job handle until the verifier process exits.
    class BasicLimits(ctypes.Structure):
        _fields_ = [("process_time", ctypes.c_int64), ("job_time", ctypes.c_int64),
                    ("flags", wintypes.DWORD), ("min_ws", ctypes.c_size_t),
                    ("max_ws", ctypes.c_size_t), ("processes", wintypes.DWORD),
                    ("affinity", ctypes.c_size_t), ("priority", wintypes.DWORD),
                    ("scheduling", wintypes.DWORD)]

    class ExtendedLimits(ctypes.Structure):
        _fields_ = [("basic", BasicLimits), ("io", ctypes.c_uint64 * 6),
                    ("memory", ctypes.c_size_t * 4)]

    kernel = ctypes.windll.kernel32
    kernel.CreateJobObjectW.restype = wintypes.HANDLE
    job = wintypes.HANDLE(kernel.CreateJobObjectW(None, None))
    limits = ExtendedLimits()
    limits.basic.flags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    if not job or not kernel.SetInformationJobObject(job, 9, ctypes.byref(limits), ctypes.sizeof(limits)):
        raise ctypes.WinError()
    if not kernel.AssignProcessToJobObject(job, wintypes.HANDLE(-1)):
        raise ctypes.WinError()


def fixture(source, output, command):
    source = Path(source).resolve(strict=True)
    output = Path(output).resolve(strict=True)
    world = output / "fixture-copy"
    if world.resolve() != world or source.is_relative_to(world) or world.is_relative_to(source):
        raise ValueError("unsafe fixture copy destination")
    mirror = subprocess.run(["robocopy.exe", source, world, "/MIR", "/XJ", "/MT:6", "/R:0", "/W:0",
                             "/XD", ".git", "/XF", ".git", "/NP", "/NFL", "/NDL", "/NJH", "/NJS"],
                            **HIDDEN, timeout=300)
    if mirror.returncode >= 8:
        raise RuntimeError(f"fixture copy failed with status {mirror.returncode}")
    config = world / "config/config.txt"
    settings = config.read_bytes()
    config.write_bytes(re.sub(rb"(?mi)^(HUB|TTS_HTTP_URL|TTS_HTTP_TOKEN|TOAST_NOTIFICATION_ON_INIT)(?=\s|$)",
                              rb"#\1", settings))
    if digest(source / "tgstation.dmb") != digest(world / "tgstation.dmb"):
        raise RuntimeError("private DMB differs from fixture")
    # Pre-read the same resource archive and executable before both measurements.
    digest(world / "tgstation.rsc")
    subprocess.run(command, **HIDDEN, check=True)


class Memory(ctypes.Structure):
    _fields_ = [("size", wintypes.DWORD), ("faults", wintypes.DWORD), ("peak", ctypes.c_size_t),
                ("working_set", ctypes.c_size_t), ("other", ctypes.c_size_t * 6)]


def peak_bytes(handle):
    mem = Memory()
    mem.size = ctypes.sizeof(mem)
    if not ctypes.windll.psapi.GetProcessMemoryInfo(handle, ctypes.byref(mem), mem.size):
        raise ctypes.WinError()
    return mem.peak


def cpu_seconds(handle):
    values = [ctypes.c_uint64() for _ in range(4)]
    if not ctypes.windll.kernel32.GetProcessTimes(handle, *(ctypes.byref(v) for v in values)):
        raise ctypes.WinError()
    return (values[2].value + values[3].value) / 10_000_000


def boot(binary, output, label):
    binary, output = Path(binary), Path(output)
    world = output / "fixture-copy"
    digest(binary)
    stdout = output / (label + ".stdout")
    stderr = output / (label + ".stderr")
    command = [binary, "tgstation.dmb", "--auto", "--quiet", "--boot", "--until-mc", "90000",
               "--boot-progress", "--error-sites", "--boot-max-rss-mib", "6144", "--boot-wall-limit", "240"]
    with stdout.open("wb") as so, stderr.open("wb") as se:
        begin = time.perf_counter()
        with subprocess.Popen(command, cwd=world, stdout=so, stderr=se, **HIDDEN) as child:
            handle = wintypes.HANDLE(child._handle)
            print(f"{label} PID {child.pid}", flush=True)
            peak = 0
            try:
                while child.poll() is None:
                    peak = max(peak, peak_bytes(handle))
                    if peak > 6144 * 2**20 or time.perf_counter() - begin > 250:
                        raise RuntimeError(f"{label} exceeded external RSS/wall guard")
                    time.sleep(0.1)
                peak = max(peak, peak_bytes(handle))
                cpu = cpu_seconds(handle)
            finally:
                if child.poll() is None:
                    child.kill()
                child.wait()
            if child.returncode:
                raise RuntimeError(f"{label} exited {child.returncode}")
    log = stdout.read_bytes()
    events = [json.loads(line[14:]) for line in stderr.read_bytes().splitlines()
              if line.startswith(b"BOOT-PROGRESS ")]
    ready = [e for e in events if e["phase"] == "master_ready"]
    marker = re.search(rb"(?m)^MC initialized at tick (\d+)", log)
    if len(ready) != 1 or not marker or any(e["guard"] for e in events):
        raise RuntimeError(f"{label} missing Master marker or guard tripped")
    result = dict(pid=child.pid, master_tick=int(marker[1]), wall_s=ready[0]["wall_seconds"], cpu_s=cpu,
                  peak_mib=peak / 2**20, dmb_sha256=digest(world / "tgstation.dmb"),
                  exe_sha256=digest(binary))
    if min(result[k] for k in ("wall_s", "cpu_s", "peak_mib")) <= 0:
        raise RuntimeError(f"{label} missing process measurements")
    (output / (label + ".json")).write_text(json.dumps(result, indent=2), encoding="utf-8")


def micro(base, candidate, output):
    benches = {}
    for name in BENCHES:
        dmb = ROOT / "tests/probes_diff" / name / (name + ".dmb")
        commands = {}
        values = {"base": [], "candidate": []}
        for label, binary in (("base", base), ("candidate", candidate)):
            cmd = [binary, dmb, "--auto", "--boot-max-rss-mib", "1024", "--boot-wall-limit", "60"]
            listing = subprocess.run(cmd, cwd=dmb.parent, capture_output=True, check=True, timeout=65, **HIDDEN)
            match = re.search(rb"(?m)^proc\[(\d+)\] path=/proc/bench\b", listing.stdout)
            if not match:
                raise RuntimeError(f"{name}: missing /proc/bench in {label}")
            commands[label] = [*cmd, "--quiet", "--exec", match[1].decode()]
        for pair in range(11):  # Pair zero warms both processes and data pages.
            for label in (list(commands) if pair % 2 == 0 else list(reversed(commands))):
                start = time.perf_counter()
                run = subprocess.run(commands[label], cwd=dmb.parent, capture_output=True,
                                     check=True, timeout=65, **HIDDEN)
                elapsed = (time.perf_counter() - start) * 1000
                if b"EXEC ok result=100 (tag 0x2a)" not in run.stdout.splitlines():
                    raise RuntimeError(f"{name}: wrong {label} checksum, pair {pair}")
                if pair:
                    values[label].append(elapsed)
        benches[name] = values
        print(name, {k: statistics.median(v) for k, v in values.items()}, flush=True)
        Path(output).write_text(json.dumps(benches, indent=2), encoding="utf-8")


if __name__ == "__main__":
    mode, *args = sys.argv[1:]
    if mode == "fixture":
        fixture(args[0], args[1], args[2:])
    elif mode == "boot":
        boot(*args)
    elif mode == "micro":
        micro(*args)
    else:
        raise SystemExit("unknown worker")
