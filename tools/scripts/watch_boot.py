#!/usr/bin/env python3
"""Run a headless boot and watch it, instead of waiting on a timeout.

    python tools/scripts/watch_boot.py                       # /tg/station, release build
    python tools/scripts/watch_boot.py --build fast --profile
    python tools/scripts/watch_boot.py --dmb path/to/x.dmb -- --until-mc 600

Starts byond-dmb (no console window) with `--auto --boot --boot-progress
--until-mc 3000 --quiet --error-sites` plus anything after `--`, reads its BOOT-PROGRESS lines as they
arrive and prints one status line every --every seconds: wall time, tick, phase,
proc calls per second, live objects, RSS and the proc chain it is in. The last
successful run's time to MC init is shown as the ETA.

It stops the boot itself, and says why, when:
  - MC init finishes (exit 0; --keep-running lets it continue),
  - proc calls stay under --stall-rate per second for --stall-sec seconds
    without tick or object progress while MC init is unfinished (exit 3),
  - --max-sec of wall time pass (exit 4),
  - the process exits by itself (its exit code).

Full stdout/stderr are kept in --logs (default %TEMP%/rustyond-boot) for grep.
With --profile it sets RUSTYOND_PROFILE=1 and passes the runtime's per-interval
profile tables ([prof]/[proself]/[profop]) through. Profiling roughly doubles
the boot time (every proc call is timed), so compare profiled runs with each
other, not with unprofiled ones.
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(Path(__file__).resolve().parent))
from winproc import popen  # noqa: E402  (no console windows)
from checkout import sibling  # noqa: E402
STATE = Path(tempfile.gettempdir()) / "rustyond-boot-last.json"


class StallMonitor:
    def __init__(self, min_rate, timeout):
        self.min_rate = min_rate
        self.timeout = timeout
        self.activity = None
        self.slow_since = None

    def stalled(self, vm, rate, now):
        activity = (vm.get("tick"), vm.get("object_slots"), vm.get("live_objects"))
        if activity != self.activity:
            self.activity = activity
            self.slow_since = None
        if rate is None or rate >= self.min_rate:
            self.slow_since = None
            return False
        if self.slow_since is None:
            self.slow_since = now
        return now - self.slow_since >= self.timeout


def main():
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--dmb", default=str(sibling("tgstation") / "tgstation.dmb"))
    ap.add_argument("--build", default="release", help="target/<build>/byond-dmb.exe")
    ap.add_argument("--exe", help="runtime binary (overrides --build)")
    ap.add_argument("--every", type=float, default=10)
    ap.add_argument("--stall-rate", type=float, default=500, help="proc calls/s below which the boot counts as stalled")
    ap.add_argument("--stall-sec", type=float, default=30)
    ap.add_argument("--max-sec", type=float, default=900)
    ap.add_argument("--keep-running", action="store_true", help="don't stop at MC init")
    ap.add_argument("--until-init-complete", action="store_true",
                    help="keep running past MC init and stop at TG's 'Initializations complete' line")
    ap.add_argument("--profile", action="store_true", help="RUSTYOND_PROFILE=1")
    ap.add_argument("--logs", default=str(Path(tempfile.gettempdir()) / "rustyond-boot"))
    ap.add_argument("extra", nargs="*", help="extra runtime arguments (after --)")
    args = ap.parse_args()

    exe = Path(args.exe) if args.exe else REPO / "target" / args.build / "byond-dmb.exe"
    dmb = Path(args.dmb).resolve()
    if not dmb.is_file():
        sys.exit(f"no such .dmb: {dmb}")
    from build_tg import warn_if_stale
    warn_if_stale(dmb)
    tick_limit = [] if "--until-mc" in args.extra else ["--until-mc", "3000"]
    cmd = [str(exe), dmb.name, "--auto", "--boot", "--boot-progress", *tick_limit, "--quiet", "--error-sites", *args.extra]
    logs = Path(args.logs)
    logs.mkdir(parents=True, exist_ok=True)
    out_path, err_path = logs / "stdout.txt", logs / "stderr.txt"
    env = dict(os.environ)
    if args.profile:
        env["RUSTYOND_PROFILE"] = "1"
        env.setdefault("RUSTYOND_PROFILE_EVERY", str(int(max(10, args.every * 3))))

    # One remembered run per (world, build, profile), so a minimal TG boot doesn't replace
    # the full station's ETA.
    run_key = f"{dmb}|{exe.parent.name}|{args.profile}"
    runs = {}
    if STATE.exists():
        try:
            runs = json.loads(STATE.read_text())
            if not isinstance(runs, dict) or "dmb" in runs:
                runs = {}
        except (OSError, ValueError):
            runs = {}
    eta = runs.get(run_key)
    print(f"boot: {' '.join(cmd)}  (cwd {dmb.parent})")
    if eta:
        print(f"ETA: last run reached MC init at tick {eta['tick']} after {eta['seconds']:.0f} s ({eta['build']})")
    print(f"logs: {out_path} / {err_path}")

    proc = popen(cmd, cwd=dmb.parent, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                 text=True, encoding="utf-8", errors="replace", bufsize=1)
    state = {"progress": None, "mc": None, "init_complete": None, "errors": 0, "lines": 0}
    lock = threading.Lock()

    def pump(stream, path, is_err):
        with open(path, "w", encoding="utf-8") as sink:
            for line in stream:
                sink.write(line)
                with lock:
                    state["lines"] += 1
                    if is_err and line.startswith("BOOT-PROGRESS "):
                        try:
                            state["progress"] = json.loads(line[len("BOOT-PROGRESS "):])
                        except ValueError:
                            pass
                    elif line.startswith("MC initialized at tick"):
                        state["mc"] = line.strip()
                    elif "Initializations complete" in line:
                        state["init_complete"] = line.strip()
                    elif "runtime error" in line or (line.startswith("[") and "] Runtime in " in line):
                        state["errors"] += 1
                if line.startswith("[prof") or line.startswith("MC initial") or "Initializations complete" in line:
                    print(line.rstrip(), flush=True)

    threads = [threading.Thread(target=pump, args=(proc.stdout, out_path, False), daemon=True),
               threading.Thread(target=pump, args=(proc.stderr, err_path, True), daemon=True)]
    for t in threads:
        t.start()

    start = time.monotonic()
    last_print = 0.0
    last_calls, last_calls_t = None, start
    stall = StallMonitor(args.stall_rate, args.stall_sec)
    verdict, code = None, None
    while True:
        time.sleep(0.5)
        now = time.monotonic()
        wall = now - start
        with lock:
            p, mc, init_complete, errors = state["progress"], state["mc"], state["init_complete"], state["errors"]
        vm = (p or {}).get("vm") or {}
        calls = vm.get("proc_calls")
        rate = None
        if calls is not None:
            if last_calls is not None and now > last_calls_t:
                rate = (calls - last_calls) / (now - last_calls_t)
            if last_calls is None or now - last_calls_t >= 2:
                last_calls, last_calls_t = calls, now
        if now - last_print >= args.every:
            last_print = now
            chain = " > ".join(c.rsplit("/", 1)[-1] for c in (vm.get("chain") or [])[-3:])
            rss = (p or {}).get("rss_bytes") or 0
            print(f"[{wall:6.0f}s] tick={vm.get('tick')} phase={(p or {}).get('phase')} "
                  f"calls/s={rate if rate is None else round(rate)} objects={vm.get('live_objects')} "
                  f"rss={rss / 2**20:.0f}MiB errors={errors} {chain}", flush=True)
        if args.until_init_complete:
            if init_complete:
                verdict, code = init_complete, 0
                break
        elif mc and not args.keep_running:
            verdict, code = mc, 0
            break
        if proc.poll() is not None:
            verdict, code = f"process exited with {proc.returncode}", proc.returncode
            break
        if not mc and rate is not None and wall > args.stall_sec:
            if stall.stalled(vm, rate, now):
                chain = " > ".join((vm.get("chain") or [])[-4:]) or "(no active chain: waiting on sleeping tasks)"
                verdict, code = (f"STALL: under {args.stall_rate:.0f} proc calls/s with no tick/object progress for "
                                 f"{args.stall_sec:.0f} s at tick {vm.get('tick')} phase={(p or {}).get('phase')} "
                                 f"in {chain}; rerun with --profile to see where the time goes"), 3
                break
        if wall > args.max_sec:
            verdict, code = f"gave up after {args.max_sec:.0f} s at tick {vm.get('tick')}", 4
            break

    if proc.poll() is None:
        proc.kill()
        proc.wait()
    for t in threads:
        t.join(timeout=5)
    mc = state["mc"]
    completed = state["init_complete"] if args.until_init_complete else mc
    if code == 0 and not completed:
        milestone = "World initialization" if args.until_init_complete else "MC initialization"
        verdict, code = f"{milestone} did not complete", 2
    wall = time.monotonic() - start
    print(f"result: {verdict}  ({wall:.0f} s, {state['errors']} runtime error lines)")
    if code == 0 and mc:
        try:
            tick = int(mc.split("tick", 1)[1].split(",", 1)[0])
            runs[run_key] = {"tick": tick, "seconds": wall, "build": exe.parent.name}
            STATE.write_text(json.dumps(runs, indent=1))
        except (ValueError, IndexError, OSError):
            pass
    sys.exit(code if code is not None else 1)


if __name__ == "__main__":
    main()
