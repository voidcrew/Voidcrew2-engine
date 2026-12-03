"""Live check of client/New's return value on dd.exe and rustyond.

Serves each world in tests/live/clientnew/ (case_a.dme .. case_f.dme, case_v.dme,
case_g.dme; the cases are described in clientnew.dm and clientnew_dup.dm) on
dd.exe and on rustyond, connects one stock DreamSeeker on the hidden test desktop
(seeker.ps1), waits for the world's `CN: done` line and
prints the `CN:` lines each engine logged, side by side per case. Exit code 1 when
any case differs between the engines.

    python tools/scripts/machine_slot.py live -- python -I tests/live/client_new.py [--build fast] [--cases a,c]
    python tools/scripts/machine_slot.py live -- python -I tests/live/client_new.py --seq [--build fast]

--seq serves case_seq.dme once per engine and connects five times in a row (cases b, c,
d, e, f in one session), waiting each time for the world's `conn N settled` line before
closing that client.

Run it with the live slot held: it opens a DreamSeeker (never shown). Keys differ by
design (dd.exe uses the pager's account, rustyond a Guest key), so the world logs
only whether a key is set.

dd.exe 516.1667 (2026-11-22): the return value is ignored (--seq adds: returning 1
changes nothing, a New that sleeps before ..() is admitted when it returns, and a
reconnect with the same key gets the mob that key already has; the per-connection
check of a refused client never logs, as a sleeper whose src was deleted ends). (a) ..() then null: admitted
on /mob/player. (b) null without ..(): client/Del runs, no mob, the link ends. (c) its
own mob, then null: admitted on that mob. (d) ..() then another mob: stays on
/mob/player. (g) two /client/New definitions: the second runs, and its ..() runs the
first before the built-in admits the client. rustyond matches. The `mobs=N` count is
left out of the comparison unless --strict: rustyond does not garbage-collect an
unreferenced mob with no loc (case d's /mob/other), which dd.exe does.
"""

import argparse
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(ROOT / "tools" / "scripts"))
import winproc  # noqa: E402

WORLDS = HERE / "clientnew"
SERVE = ROOT / "tools" / "scripts" / "serve.py"
SEEKER = HERE / "seeker.ps1"
LOGDIR = Path(tempfile.gettempdir()) / "rustyond-serve"
PORTS = {"dd": 26041, "ours": 26042}
TITLE = "Live Test ClientNew"


def byond_bin():
    return Path(os.environ.get("BYOND_BIN") or r"C:\Program Files (x86)\BYOND\bin")


def seeker(*args, check=False):
    cmd = ["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(SEEKER), *args]
    r = winproc.run(cmd, capture_output=True, text=True, errors="replace")
    if check and r.returncode != 0:
        print(r.stdout + r.stderr)
    return r


def cn_lines(port):
    out = []
    for suffix in (".out", ".err"):
        p = LOGDIR / f"{port}{suffix}"
        if p.exists():
            out += [l.split("CN: ", 1)[1].strip() for l in p.read_text(errors="replace").splitlines() if "CN: " in l]
    return out


def run_case(engine, dmb, build, timeout):
    port = PORTS[engine]
    cmd = [sys.executable, "-I", str(SERVE), "start", "--engine", engine, "--dmb", str(dmb), "--port", str(port)]
    if engine == "ours":
        cmd += ["--build", build]
    r = winproc.run(cmd, capture_output=True, text=True, errors="replace")
    if r.returncode != 0:
        return [f"(server did not start: {r.stdout.strip()} {r.stderr.strip()})"]
    try:
        # The world logs for 8 s after world/New; connect at once. A refused
        # connection may never show a game window, so a failed start is data too.
        seeker("-Action", "start", "-Port", str(port), "-Title", TITLE, "-WaitSec", "15")
        end = time.time() + timeout
        while time.time() < end and "done" not in cn_lines(port):
            time.sleep(0.5)
        lines = cn_lines(port)
    finally:
        seeker("-Action", "close", "-Title", TITLE)
        seeker("-Action", "cleanup")
        winproc.run([sys.executable, "-I", str(SERVE), "stop", "--port", str(port)], capture_output=True)
    return lines


def run_seq(engine, dmb, build, conns, timeout):
    """One server, `conns` connections one after another; the CN: lines."""
    port = PORTS[engine]
    cmd = [sys.executable, "-I", str(SERVE), "start", "--engine", engine, "--dmb", str(dmb), "--port", str(port)]
    if engine == "ours":
        cmd += ["--build", build]
    r = winproc.run(cmd, capture_output=True, text=True, errors="replace")
    if r.returncode != 0:
        return [f"(server did not start: {r.stdout.strip()} {r.stderr.strip()})"]
    try:
        for n in range(1, conns + 1):
            seeker("-Action", "start", "-Port", str(port), "-Title", TITLE, "-WaitSec", "15")
            end = time.time() + timeout
            while time.time() < end and not any(l.startswith(f"conn {n} settled") for l in cn_lines(port)):
                time.sleep(0.5)
            seeker("-Action", "close", "-Title", TITLE)
            seeker("-Action", "cleanup")
            time.sleep(1.5)  # let the server see the close (client/Del, Logout)
        return cn_lines(port)
    finally:
        winproc.run([sys.executable, "-I", str(SERVE), "stop", "--port", str(port)], capture_output=True)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--build", default="fast", help="rustyond build (target/<build>)")
    ap.add_argument("--cases", default="a,b,c,d,e,g")
    ap.add_argument("--engines", default="dd,ours")
    ap.add_argument("--timeout", type=float, default=30)
    ap.add_argument("--strict", action="store_true", help="also compare the mobs=N counts")
    ap.add_argument("--seq", action="store_true", help="case_seq.dme: five connections in one session")
    a = ap.parse_args()
    dm = byond_bin() / "dm.exe"
    differ = 0
    if a.seq:
        a.cases = "seq"
    for case in a.cases.split(","):
        dme = WORLDS / f"case_{case}.dme"
        r = winproc.run([str(dm), dme.name], cwd=WORLDS, capture_output=True, text=True)
        if r.returncode != 0:
            print(r.stdout + r.stderr)
            sys.exit(f"compile failed: {dme}")
        got = {}
        for engine in a.engines.split(","):
            if case == "seq":
                got[engine] = run_seq(engine, dme.with_suffix(".dmb"), a.build, 5, a.timeout)
            else:
                got[engine] = run_case(engine, dme.with_suffix(".dmb"), a.build, a.timeout)
        print(f"=== case {case}")
        for engine, lines in got.items():
            print(f"--- {engine}")
            for l in lines:
                print("  " + l)
        def key(lines):
            # The once-a-second report lines interleave with the login by timing;
            # compare the last one (t=8), after the login has settled.
            kept = [l for l in lines if not l.startswith("t=") or l.startswith("t=8 ")]
            return tuple(l if a.strict else re.sub(r" mobs=\d+", "", l) for l in kept)
        if len(set(key(v) for v in got.values())) > 1:
            differ += 1
            print("*** engines differ")
    return 1 if differ else 0


if __name__ == "__main__":
    sys.exit(main())
