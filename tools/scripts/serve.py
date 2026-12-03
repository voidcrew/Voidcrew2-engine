#!/usr/bin/env python3
"""Start and stop test servers without windows, tracking exactly what was started.

    python tools/scripts/serve.py start --engine dd   --dmb tests/live/live.dmb --port 26001
    python tools/scripts/serve.py start --engine ours --dmb tests/live/live.dmb --port 26002 --build fast
    python tools/scripts/serve.py status
    python tools/scripts/serve.py stop --port 26002
    python tools/scripts/serve.py stop --all

Servers start with no console window, in the DMB's folder, with their output in
%TEMP%/rustyond-serve/<port>.out/.err (read those, or `seeker.ps1 -Action
waitlog`, for readiness lines). Each start writes a pidfile; `stop` ends only
pids from those files, so other dd.exe or byond-dmb processes on the machine
(the user's, another session's) are never touched. --max-sec (default 900)
stops a forgotten server by itself. Use `--max-sec 0` for a server that
stays up until explicitly stopped. `start` returns once the port accepts
connections.
"""

import argparse
import contextlib
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from winproc import alive, kill, popen  # noqa: E402  (no console windows, no tasklist)

REPO = Path(__file__).resolve().parents[2]
STATE = Path(tempfile.gettempdir()) / "rustyond-serve"


def byond_bin():
    return Path(os.environ.get("BYOND_BIN", r"C:\Program Files (x86)\BYOND\bin"))


def listening(port, address):
    with socket.socket() as s:
        s.settimeout(0.3)
        return s.connect_ex((address, port)) == 0


@contextlib.contextmanager
def port_lock(pidfile):
    # The watcher and a new launch can race after the old process signals.
    # Serialize receipt ownership checks with replacement/removal on Windows.
    if os.name != "nt":
        yield
        return
    import msvcrt
    with pidfile.with_suffix(".lock").open("a+b") as lock:
        lock.seek(0)
        msvcrt.locking(lock.fileno(), msvcrt.LK_LOCK, 1)
        try:
            yield
        finally:
            lock.seek(0)
            msvcrt.locking(lock.fileno(), msvcrt.LK_UNLCK, 1)


def start(args):
    if args.max_sec < 0:
        raise SystemExit("--max-sec must be nonnegative")
    STATE.mkdir(exist_ok=True)
    pidfile = STATE / f"{args.port}.json"
    with port_lock(pidfile):
        proc, address = launch(args, pidfile)
    deadline = time.time() + args.wait_sec
    logs = "" if args.discard_server_output else f"; logs {STATE}\\{args.port}.out/.err"
    while time.time() < deadline:
        if proc.poll() is not None:
            raise SystemExit(f"server exited with {proc.returncode}{logs}")
        if listening(args.port, address):
            print(f"{args.engine} listening on {address}:{args.port} (pid {proc.pid}){logs}")
            return
        time.sleep(0.3)
    raise SystemExit(f"pid {proc.pid} is running but not listening on {args.port} after {args.wait_sec} s")


def launch(args, pidfile):
    if pidfile.exists():
        old = json.loads(pidfile.read_text())
        if alive(old["pid"]):
            raise SystemExit(f"port {args.port} already has our server (pid {old['pid']}); stop it first")
    address = args.bind_address or "127.0.0.1"
    if listening(args.port, address):
        raise SystemExit(f"something else is already listening on {args.port}")
    dmb = Path(args.dmb).resolve()
    from build_tg import warn_if_stale
    warn_if_stale(dmb)
    if args.engine == "dd":
        cmd = [str(byond_bin() / "dd.exe"), dmb.name, str(args.port), "-trusted", "-invisible"]
        if args.bind_address:
            cmd.extend(["-ip", address, "-ports", str(args.port), "-nowebclient"])
    else:
        exe = Path(args.exe) if args.exe else REPO / "target" / args.build / "byond-dmb.exe"
        cmd = [str(exe), dmb.name, "--auto", "--listen", f"{address}:{args.port}", "--ticks", *args.extra]
    out = open(os.devnull if args.discard_server_output else STATE / f"{args.port}.out", "w")
    err = open(os.devnull if args.discard_server_output else STATE / f"{args.port}.err", "w")
    proc = popen(cmd, cwd=dmb.parent, stdout=out, stderr=err)
    deadline = time.time() + args.max_sec if args.max_sec else None
    pidfile.write_text(json.dumps({"pid": proc.pid, "engine": args.engine, "dmb": str(dmb), "cmd": cmd,
                                   "deadline": deadline}))
    # Keep the exact Windows process object alive until its exit code is read.
    # A killed or fast-failed engine cannot write its own final record.
    if os.name == "nt":
        job_log = os.environ.get("RUSTYOND_JOB_LOG")
        sidecar = (dmb.parent / (job_log or "rustyond.log")).with_suffix(".exit.log") if args.engine == "ours" else None
        try:
            start_process_watcher(proc, pidfile, deadline, sidecar, err)
        except BaseException:
            proc.kill()
            proc.wait()
            pidfile.unlink(missing_ok=True)
            raise
    else:
        watchdog = [sys.executable, "-I", str(Path(__file__).resolve()), "watchdog", "--port", str(args.port)]
        popen(watchdog, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL)
    return proc, address


def stop_port(port):
    pidfile = STATE / f"{port}.json"
    if not pidfile.parent.exists():
        return f"{port}: nothing of ours"
    with port_lock(pidfile):
        if not pidfile.exists():
            return f"{port}: nothing of ours"
        info = json.loads(pidfile.read_text())
        if alive(info["pid"]):
            kill(info["pid"])
        pidfile.unlink()
        return f"{port}: stopped {info['engine']} pid {info['pid']}"


def stop(args):
    ports = [p.stem for p in STATE.glob("*.json")] if args.all else [str(args.port)]
    for port in ports:
        print(stop_port(port))


def status(_args):
    rows = sorted(STATE.glob("*.json")) if STATE.exists() else []
    if not rows:
        print("no servers of ours")
    for p in rows:
        info = json.loads(p.read_text())
        state = "running" if alive(info["pid"]) else "gone"
        print(f"{p.stem}: {info['engine']} pid {info['pid']} {state} {info['dmb']}")


def archive(args):
    target = Path(args.out).resolve()
    target.mkdir(parents=True, exist_ok=True)
    sources = [STATE / f"{args.port}.{suffix}" for suffix in ("out", "err", "json")]
    present = [source for source in sources if source.is_file()]
    if not present:
        raise SystemExit(f"no server logs for port {args.port} in {STATE}")
    if any((target / source.name).exists() for source in present):
        raise SystemExit(f"archive already contains server files: {target}")
    for source in present:
        shutil.copy2(source, target / source.name)
    print(f"archived {len(present)} server files to {target}")


def start_process_watcher(proc, pidfile, deadline, sidecar, err):
    import _winapi

    # Popen still holds the process, including if it exited during startup.
    # Inherit just this handle in the watcher. Waiting or enforcing the deadline
    # remains safe if the port has since been reused by a different server.
    access = _winapi.SYNCHRONIZE | 0x1000 | 0x0001  # query-limited and terminate
    handle = _winapi.OpenProcess(access, True, proc.pid)
    try:
        si = subprocess.STARTUPINFO(lpAttributeList={"handle_list": [handle]})
        cmd = [sys.executable, "-I", "-B", str(Path(__file__).resolve()), "watch-process",
               str(handle), str(proc.pid), str(pidfile)]
        if deadline is not None:
            cmd.extend(["--deadline", str(deadline)])
        if sidecar:
            cmd.extend(["--sidecar", str(sidecar)])
        return popen(cmd, startupinfo=si, stderr=err, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    finally:
        _winapi.CloseHandle(handle)


def watch_process(args):
    import _winapi

    reason = "process signaled"
    try:
        while True:
            timeout = _winapi.INFINITE if args.deadline is None else min(
                0xfffffffe, max(0, int((args.deadline - time.time()) * 1000)))
            result = _winapi.WaitForSingleObject(args.handle, timeout)
            if result == _winapi.WAIT_OBJECT_0:
                break
            if result != _winapi.WAIT_TIMEOUT:
                raise OSError(f"unexpected process wait result {result}")
            if time.time() >= args.deadline:
                try:
                    _winapi.TerminateProcess(args.handle, 1)
                    reason = "serve.py wall deadline"
                except PermissionError:
                    # The process can exit between the timeout and TerminateProcess.
                    if _winapi.WaitForSingleObject(args.handle, 0) != _winapi.WAIT_OBJECT_0:
                        raise
                _winapi.WaitForSingleObject(args.handle, _winapi.INFINITE)
                break
        code = _winapi.GetExitCodeProcess(args.handle)
        row = (f"[rustyond-supervisor] unix_ms={time.time_ns() // 1000000} pid={args.pid} "
               f"exit_code={code} hex=0x{code:08x} reason={reason}")
        print(row, file=sys.stderr, flush=True)
        if args.sidecar:
            with args.sidecar.open("a", encoding="utf-8") as f:
                print(row, file=f)
    finally:
        # A new launch may own the port already. Guard against removing its receipt.
        try:
            with port_lock(args.pidfile):
                if args.pidfile.exists() and json.loads(args.pidfile.read_text())["pid"] == args.pid:
                    args.pidfile.unlink()
        finally:
            _winapi.CloseHandle(args.handle)


def watchdog(args):
    pidfile = STATE / f"{args.port}.json"
    while pidfile.exists():
        info = json.loads(pidfile.read_text())
        if not alive(info["pid"]):
            pidfile.unlink(missing_ok=True)
            return
        if info["deadline"] is not None and time.time() > info["deadline"]:
            stop_port(args.port)
            return
        time.sleep(5)


def main():
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("start")
    s.add_argument("--engine", choices=["dd", "ours"], required=True)
    s.add_argument("--dmb", required=True)
    s.add_argument("--port", type=int, required=True)
    s.add_argument("--bind-address", help="bind the game socket to this local IPv4 address (DD game port only)")
    s.add_argument("--build", default="release")
    s.add_argument("--exe")
    s.add_argument("--discard-server-output", action="store_true",
                   help="discard raw server output for privacy-sensitive client tests")
    s.add_argument("--max-sec", type=float, default=900)
    s.add_argument("--wait-sec", type=float, default=120)
    s.add_argument("extra", nargs="*")
    t = sub.add_parser("stop")
    t.add_argument("--port", type=int)
    t.add_argument("--all", action="store_true")
    sub.add_parser("status")
    a = sub.add_parser("archive", help="preserve logs before another run overwrites them")
    a.add_argument("--port", type=int, required=True)
    a.add_argument("--out", required=True)
    w = sub.add_parser("watchdog")
    w.add_argument("--port", type=int, required=True)
    monitor = sub.add_parser("watch-process", help=argparse.SUPPRESS)
    monitor.add_argument("handle", type=int)
    monitor.add_argument("pid", type=int)
    monitor.add_argument("pidfile", type=Path)
    monitor.add_argument("--deadline", type=float)
    monitor.add_argument("--sidecar", type=Path)
    args = ap.parse_args()
    {"start": start, "stop": stop, "status": status, "archive": archive, "watchdog": watchdog,
     "watch-process": watch_process}[args.cmd](args)


if __name__ == "__main__":
    main()
