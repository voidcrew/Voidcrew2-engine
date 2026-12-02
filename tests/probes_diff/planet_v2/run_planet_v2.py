"""Compare every v2 placement in order, varying worker count and drain batch size."""
import argparse
import os
from pathlib import Path
import re
import subprocess

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
KINDS = {"eager", "objects", "mobs", "spawners", "megafauna", "anomalies", "bleed", "links", "ruins"}


def run(cmd, env):
    process = subprocess.run(cmd, cwd=HERE, env=env, capture_output=True, timeout=60,
                             stdin=subprocess.DEVNULL, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    log = (process.stdout + process.stderr).decode(errors="replace")
    if process.returncode:
        raise RuntimeError(log)
    return log


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/release/byond-dmb.exe")
    parser.add_argument("--skip-compile", action="store_true")
    args = parser.parse_args()
    env = dict(os.environ, RUSTYOND_BRIDGE="1", RUSTYOND_BRIDGE_DISABLE="", RUSTYOND_JOB_LATENCY="2")
    if not args.skip_compile:
        dm = Path(os.environ.get("BYOND_BIN", r"C:\Program Files (x86)\BYOND\bin")) / "dm.exe"
        log = run([dm, "planet_v2.dme"], env)
        if "0 errors, 0 warnings" not in log:
            raise RuntimeError(log)
    command = [args.runtime.resolve(), "planet_v2.dmb", "--auto", "--boot-max-rss-mib", "256",
               "--boot-wall-limit", "45"]
    mapping = run(command, env)
    procs = [re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", mapping)[1]
             for name in ("start_plan", "finish_plan")]
    baseline = None
    for workers, chunk in [(0, 17), (4, 101), (4, 1)]:
        log = run([*command, "--quiet", "--jobs", str(workers), "--exec-seq", ",".join(procs),
                   "--exec-seq-until", "done:"], dict(env, PLANET_TEST_CHUNK=str(chunk)))
        done = re.search(r" -> done:ok ([0-9a-f]{16}) ([0-9a-f]{32}) \(tag 0x06\)", log)
        rows = re.findall(r"V2 (\w+) (\d+) ([0-9a-f]{32})", log)
        if not done or " -> started (tag 0x06)" not in log or len(rows) != len(KINDS) or {r[0] for r in rows} != KINDS:
            raise RuntimeError(log[-8000:])
        receipt = (done.groups(), rows)
        if baseline is not None and receipt != baseline:
            raise RuntimeError(f"different plan: {baseline} != {receipt}")
        baseline = receipt
        print(f"PASS workers={workers} chunk={chunk} hash={done[1]} dump={done[2]} "
              + " ".join(f"{k}={n}" for k, n, _ in rows), flush=True)


if __name__ == "__main__":
    main()
