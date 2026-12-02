"""Run the precompiled bridge probe on both backing stores and with inline/worker jobs."""
import argparse
import os
from pathlib import Path
import re
import subprocess

here = Path(__file__).resolve().parent
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("runtime", type=Path)
args = parser.parse_args()
cmd = [args.runtime.resolve(), "probe.dmb", "--auto", "--boot-wall-limit", "45",
       "--boot-max-rss-mib", "256"]

def run(args, env):
    proc = subprocess.run(args, cwd=here, env=env, capture_output=True, timeout=60,
                          creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    log = (proc.stdout + proc.stderr).decode(errors="replace")
    if proc.returncode:
        raise RuntimeError(log[-4000:])
    return log

env = dict(os.environ, RUSTYOND_BRIDGE="1", RUSTYOND_BRIDGE_DISABLE="")
mapping = run(cmd, env)
ids = [re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", mapping)[1]
       for name in ("ruin_start", "ruin_finish")]
baseline = None
for tiles in ("off", "all"):
    for workers in ("0", "4"):
        log = run([*cmd, "--quiet", "--jobs", workers, "--exec-seq", ",".join(ids),
                   "--exec-seq-until", "done:"], dict(env, RUSTYOND_TILES=tiles))
        result = re.search(r" -> done:ok (\d+,\d+) \(tag 0x06\)", log)
        if not result or baseline and baseline != result[1]:
            raise RuntimeError(log[-4000:])
        baseline = result[1]
        print(f"PASS tiles={tiles} workers={workers} placement={baseline}", flush=True)
