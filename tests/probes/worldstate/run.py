"""Check that --exec-seq sees the world initialized by --boot."""
import argparse
from pathlib import Path
import re
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("runtime", type=Path)
runtime = parser.parse_args().runtime.resolve()
here = Path(__file__).resolve().parent


def run(*args):
    result = subprocess.run(
        [runtime, "shared.dmb", "--auto", "--boot-wall-limit", "15",
         "--boot-max-rss-mib", "512", *args],
        cwd=here, capture_output=True, timeout=20,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    log = (result.stdout + result.stderr).decode(errors="replace")
    if result.returncode:
        raise SystemExit(log)
    return log


proc = re.search(r"(?m)^proc\[(\d+)\] path=/proc/check_shared_world\b", run())
if not proc:
    raise SystemExit("shared.dmb is missing /proc/check_shared_world")
log = run("--quiet", "--boot", "--exec-seq", proc[1])
expected = f"SEQ proc[{proc[1]}] -> member 1|member 1 (tag 0x06)"
if "BOOT /world/New ok" not in log or expected not in log.splitlines():
    raise SystemExit(log)
print(expected)
