"""Run the compiled three-level recipe bridge probe on a bounded headless VM."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("runtime", type=Path)
args = parser.parse_args()
here = Path(__file__).resolve().parent
command = [str(args.runtime.resolve()), str(here / "probe.dmb"), "--auto", "--boot-wall-limit", "45",
           "--boot-max-rss-mib", "384"]
env = dict(os.environ, RUSTYOND_TILES="all", RUSTYOND_BRIDGE="1",
           RUSTYOND_BRIDGE_TEST="1", RUSTYOND_BRIDGE_DISABLE="")


def run(extra):
    result = subprocess.run(command + extra, cwd=here, env=env, text=True,
                            errors="replace", capture_output=True, stdin=subprocess.DEVNULL,
                            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0), timeout=50)
    log = result.stdout + result.stderr
    if result.returncode or "runtime error:" in log.lower():
        raise SystemExit(log[-5000:])
    return log


# Inspect the proc table without starting a world. Execute both procs in one VM.
mapping = run([])
ids = [re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", mapping)[1]
       for name in ("recipe_start", "recipe_finish")]
log = run(["--quiet", "--jobs", "8", "--exec-seq", ",".join(ids), "--exec-seq-until", "done:"])
match = re.search(r" -> done:(\{.*\}) \(tag 0x06\)", log)
if not match:
    raise SystemExit(log[-5000:])
result = json.loads(match[1])
print(json.dumps(result, indent=2))
if result["problems"] or result["mismatches"] or result["cells"] != 24 * 17 * 3:
    raise SystemExit("FAIL")
print("PASS runtimes=0")
