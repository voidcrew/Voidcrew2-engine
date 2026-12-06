"""Does the engine send a connected client what stock DreamDaemon sends, for one scripted play session?

  py -3.11 -B tools/vc/client_diff.py run --engine <engine exe> --game <Voidcrew worktree> --kit <rdheavy folder>
          --owner <name> --work <folder> [--dmb <bench dmb>] [--load-client <engine exe>] [--allow <file>]
  py -3.11 -B tools/vc/client_diff.py compare --stock <run> [--stock2 <run>] --ours <run> --out <folder> [--allow <file>]
  py -3.11 -B tools/vc/client_diff.py script

`run` compiles the Voidcrew bench DMB (unless --dmb names one), sends it and the engine to the game host, plays
the session of `clientdiff/session.py` there twice on stock DreamDaemon and once on the engine (same DMB, same
seed, same script, the same load client build), and compares the three records. It writes report.md and
report.json into <work>/report and exits 1 when the engine omits or adds something a client would act on that
`clientdiff/allow.json` (or --allow) does not list, 2 when a run or the comparison itself failed.

The two stock records are kept in <work>/stock-<key> and reused while the DMB, the script, the seed and the
load client build stay the same, so a second engine costs one run.

It needs: BYOND's dm.exe on this PC for the DMB, the rdheavy kit (remote.py reaches the game host, heavy.py
gates the compile), a Voidcrew worktree whose HEAD has the session course, and a free world slot on the host.
No DreamSeeker and no BYOND sign-in are involved: the players are the engine's own load client, as guests.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from clientdiff import session  # noqa: E402

NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)
PY = [sys.executable, "-B", "-u"]
SEED = 10836895
# What the engine is started with for a Voidcrew round on the host (the bench runner adds the rest).
ENGINE_ENV = {"RUSTYOND_BRIDGE": "1", "RUSTYOND_TILES": "all", "RUSTYOND_RENDERER_OWNED_HOLDERS": "1"}
SESSION_SECONDS = 900


def sha256(path):
    with open(path, "rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def call(log, command, cwd=None):
    """Run a command with no window, its output in `log`. Returns the exit code."""
    print(f"  {' '.join(str(c) for c in command[3:6])} ... (log {log})", flush=True)
    with open(log, "wb") as stream:
        return subprocess.run([str(c) for c in command], cwd=cwd, stdin=subprocess.DEVNULL, stdout=stream,
                              stderr=subprocess.STDOUT, creationflags=NO_WINDOW).returncode


def job_config(stock, load_client):
    config = {
        "mode": "connected_round", "session_course": True, "load_players": 1, "load_seconds": SESSION_SECONDS,
        "load_join_timeout": 180, "load_ramp": 1, "census_flights": [], "native_lighting": 1,
        "load_script": session.script(), "load_sequence": True, "load_bodies": True, "load_page_scripts": True,
        "load_picture": True,
    }
    if stock:
        config["stock_connected"] = True
    if load_client:
        config["load_client"] = load_client
    return config


class Host:
    def __init__(self, args):
        self.a = args
        self.remote = Path(args.kit) / "remote.py"
        self.work = Path(args.work)
        self.work.mkdir(parents=True, exist_ok=True)

    def compile(self):
        game = Path(self.a.game)
        sys.path.insert(0, str(game / "tools/rustdream_bench"))
        from run_bench import compile_bench_dmb
        byond = Path(os.environ.get("BYOND_BIN", "C:/Program Files (x86)/BYOND/bin"))
        dmb = compile_bench_dmb(byond, Path(self.a.kit) / "heavy.py", self.a.owner, self.work / "build", "clientdiff_bench")
        log = (self.work / "build/compile.log").read_text(encoding="utf-8", errors="replace")
        if "0 errors, 0 warnings" not in log:
            sys.exit(f"the bench DMB did not compile clean: see {self.work / 'build/compile.log'}")
        return dmb

    def sync(self, dmb, engine):
        code = call(self.work / f"sync-{Path(engine).stem}.log",
                    [*PY, self.remote, "sync", "--owner", self.a.owner, "--worktree", self.a.game, "--dmb", dmb, "--engine", engine])
        if code:
            sys.exit(f"sync of {engine} failed: see {self.work}/sync-{Path(engine).stem}.log")

    def play(self, dest, label, engine_name, stock, load_client):
        """One session on the host. Returns None, or why the run cannot be used."""
        dest.mkdir(parents=True, exist_ok=True)
        config = dest / "config.json"
        config.write_text(json.dumps(job_config(stock, load_client), indent=1), encoding="utf-8")
        env = [] if stock else [part for key, value in ENGINE_ENV.items() for part in ("--env", f"{key}={value}")]
        started = time.time()
        code = call(dest / "remote.log",
                    [*PY, self.remote, "run", "--owner", self.a.owner, "--label", label, "--out", dest, "--config", f"@{config}",
                     "--engine", engine_name, "--seed", str(self.a.seed), "--band", "1", "--timeout", str(SESSION_SECONDS + 900), *env])
        summary = dest / "summary.json"
        if not summary.is_file():
            return f"no summary.json (remote.py exit {code})"
        report = json.loads(summary.read_text(encoding="utf-8-sig"))
        print(f"  {label}: exit {code}, {time.time() - started:.0f} s, subsystem_init_total_ms {report.get('subsystem_init_total_ms')}, "
              f"complete {report.get('complete')}, runtimes {report.get('runtimes')}", flush=True)
        if report.get("error") or not report.get("complete"):
            return f"the session did not complete: {report.get('error')}"
        if not (dest / "client-sequence.jsonl").is_file():
            return "no client-sequence.jsonl"
        return None


def run(args):
    host = Host(args)
    engine = Path(args.engine)
    load_client = Path(args.load_client) if args.load_client else engine
    dmb = Path(args.dmb) if args.dmb else host.compile()
    script_text = "\n".join(session.script())
    key = hashlib.sha256(f"{sha256(dmb)} {sha256(load_client)} {args.seed}\n{script_text}".encode()).hexdigest()[:12]
    print(f"engine {engine.name} {sha256(engine)[:12]}, load client {load_client.name} {sha256(load_client)[:12]}, "
          f"dmb {dmb.name} {sha256(dmb)[:12]}, seed {args.seed}, stock key {key}", flush=True)
    host.sync(dmb, load_client)
    if load_client != engine:
        host.sync(dmb, engine)
    pinned = load_client.name if load_client != engine else None
    stock = [host.work / f"stock-{key}" / name for name in ("a", "b")]
    for index, dest in enumerate(stock):
        if (dest / "ok.txt").is_file():
            print(f"  stock run {dest.name}: reused from {dest}", flush=True)
            continue
        problem = host.play(dest, f"cd-stock-{key}-{dest.name}", load_client.name, True, None)
        if problem:
            print(f"stock run {index + 1} failed: {problem} ({dest})", flush=True)
            return 2
        (dest / "ok.txt").write_text("complete\n")
    ours = host.work / f"ours-{sha256(engine)[:12]}-{time.strftime('%m%d-%H%M%S')}"
    problem = host.play(ours, f"cd-ours-{sha256(engine)[:12]}", engine.name, False, pinned)
    if problem:
        print(f"engine run failed: {problem} ({ours})", flush=True)
        return 2
    return compare_runs(stock[0], stock[1], ours, host.work / "report", args.allow)


def compare_runs(stock, stock2, ours, out, allow):
    from clientdiff import compare
    return compare.main(Path(stock), Path(stock2) if stock2 else None, Path(ours), Path(out),
                        Path(allow) if allow else Path(__file__).resolve().parent / "clientdiff/allow.json")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="action", required=True)
    r = sub.add_parser("run")
    r.add_argument("--engine", required=True, help="the engine exe under test")
    r.add_argument("--game", required=True, help="Voidcrew worktree whose HEAD has the session course")
    r.add_argument("--kit", required=True, help="folder holding remote.py and heavy.py")
    r.add_argument("--owner", required=True, help="your owner name on the host and at the gate")
    r.add_argument("--work", required=True, help="folder for the runs, the kept stock records and the report")
    r.add_argument("--dmb", help="an already compiled bench DMB of that worktree (its .rsc beside it)")
    r.add_argument("--load-client", help="engine exe that plays the player on both servers (default: --engine)")
    r.add_argument("--allow", help="allow-list (default tools/vc/clientdiff/allow.json)")
    r.add_argument("--seed", type=int, default=SEED)
    c = sub.add_parser("compare")
    c.add_argument("--stock", required=True)
    c.add_argument("--stock2")
    c.add_argument("--ours", required=True)
    c.add_argument("--out", required=True)
    c.add_argument("--allow")
    sub.add_parser("script")
    args = parser.parse_args()
    if args.action == "script":
        print("\n".join(session.script()))
        return 0
    if args.action == "compare":
        return compare_runs(args.stock, args.stock2, args.ours, args.out, args.allow)
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
