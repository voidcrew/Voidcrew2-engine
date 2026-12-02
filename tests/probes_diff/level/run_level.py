"""Exercise the synthetic worker, then alternate parent and candidate placements."""
import argparse
import os
from pathlib import Path
import re
import statistics
import subprocess

HERE = Path(__file__).resolve().parent


def run(exe, env, *args):
    cmd = [exe, "level.dmb", "--auto", "--boot-max-rss-mib", "512",
           "--boot-wall-limit", "45", *args]
    result = subprocess.run(cmd, cwd=HERE, env=env, capture_output=True, timeout=60,
                            stdin=subprocess.DEVNULL, creationflags=subprocess.CREATE_NO_WINDOW)
    out = (result.stdout + result.stderr).decode(errors="replace")
    if result.returncode:
        raise RuntimeError(out[-6000:])
    return out


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--runtime", type=Path, required=True)
    p.add_argument("--parent", type=Path, help="also benchmark against this pinned executable")
    p.add_argument("--skip-compile", action="store_true", help="fixture was compiled in the cargo gate")
    a = p.parse_args()
    candidate = a.runtime.resolve()
    env = dict(os.environ, RUSTYOND_TILES="all", RUSTYOND_BRIDGE="1",
               RUSTYOND_BRIDGE_TEST="1", RUSTYOND_JOB_LATENCY="1", LEVEL_SIZE="0")
    listing = run(candidate, env)
    def proc(name):
        return re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", listing)[1]
    seq = ["--quiet", "--jobs", "0", "--exec-seq", proc("level_start") + "," + proc("level_finish"),
           "--exec-seq-until", "done:"]
    result = run(candidate, env, *seq)
    ok = re.search(r" -> done:ok ([0-9a-f]{16}) ", result)
    if not ok:
        raise RuntimeError(result[-8000:])
    print(f"PASS mixed, occupied, release, handles, areas, image and column overrides, release reference counts and 32x32 hash {ok[1]}", flush=True)
    if a.parent is None:
        return
    parent = a.parent.resolve()
    for size in (123, 255):
        sample = dict(env, LEVEL_SIZE=str(size))
        timings = {"parent_install": [], "parent_release": [], "install": [], "release": []}
        for pair in range(3):
            for base in ((True, False) if pair % 2 == 0 else (False, True)):
                if base:
                    log = run(parent, sample, "--quiet", "--exec-seq", proc("parent_level"))
                    match = re.search(rf" -> parent {size} ([\d.eE+-]+)ms ([\d.eE+-]+)ms", log)
                    if not match:
                        raise RuntimeError(log[-4000:])
                    timings["parent_install"].append(float(match[1]))
                    timings["parent_release"].append(float(match[2]))
                else:
                    log = run(candidate, sample, *seq)
                    match = re.search(rf" -> done:bench {size} ([\d.eE+-]+) ([\d.eE+-]+)", log)
                    if not match:
                        raise RuntimeError(log[-4000:])
                    timings["install"].append(float(match[1]))
                    timings["release"].append(float(match[2]))
            print(f"{size} pair {pair + 1}: " + " ".join(f"{k}={v[-1]} ms" for k, v in timings.items()), flush=True)
        for k, v in timings.items():
            print(f"{size} {k}: {statistics.median(v):.4f} ms [{min(v):.4f}, {max(v):.4f}]", flush=True)


if __name__ == "__main__":
    main()
