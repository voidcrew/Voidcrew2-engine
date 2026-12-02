"""Run the precompiled native planet bridge smoke with a bounded headless VM."""
import argparse
import os
from pathlib import Path
import re
import subprocess

here = Path(__file__).resolve().parent
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("runtime", type=Path)
args = parser.parse_args()
command = [args.runtime.resolve(), "probe.dmb", "--auto", "--boot-wall-limit", "45",
           "--boot-max-rss-mib", "384"]
env = dict(os.environ, RUSTYOND_TILES="all", RUSTYOND_BRIDGE="1", RUSTYOND_BRIDGE_DISABLE="")


def run(extra):
    result = subprocess.run(command + extra, cwd=here, env=env, capture_output=True,
                            stdin=subprocess.DEVNULL, timeout=60,
                            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    log = (result.stdout + result.stderr).decode(errors="replace")
    if result.returncode:
        raise RuntimeError(log[-4000:])
    return log


mapping = run([])
ids = [re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", mapping)[1]
       for name in ("native_start", "native_finish")]
log = run(["--quiet", "--jobs", "0", "--exec-seq", ",".join(ids), "--exec-seq-until", "done:"])
result = re.search(r" -> done:ok (floors=\d+ walls=\d+ ore=\d+) \(tag 0x06\)", log)
if not result or "runtime error:" in log:
    diagnostics = [line for line in log.splitlines() if "error" in line.lower() or "SEQ proc[" in line]
    raise RuntimeError("\n".join(diagnostics[:12]) + "\n" + log[-1500:])
print("PASS", result[1])
