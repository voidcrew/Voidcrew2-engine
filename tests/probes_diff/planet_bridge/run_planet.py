"""Run the engine-only planet probe in a mapped world with inline and threaded jobs."""
import argparse
import os
from pathlib import Path
import re
import struct
import subprocess

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]


def run(command, env):
    proc = subprocess.run(command, cwd=HERE, env=env, stdin=subprocess.DEVNULL,
                          capture_output=True, timeout=45,
                          creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    output = (proc.stdout + proc.stderr).decode(errors="replace")
    if proc.returncode:
        raise RuntimeError(output)
    return output


def check_installed_cells(grid):
    # Re-encode the actual installed turfs, in coordinate order, with WP-03's unit-fixture IDs.
    ids = {"a": 101, "b": 102, "c": 201, "d": 202}
    counts = [grid.count(k) for k in ids]
    if counts != [6, 23, 106, 121]:
        raise RuntimeError(f"installed turf counts {counts}")
    caves = [int(tile in "cd") for tile in grid]
    data = (struct.pack("<HH", 16, 16) + b"".join(struct.pack("<I", ids[t]) for t in grid)
            + bytes(caves) + b"".join(struct.pack("<H", i) for i in caves))
    value = 0xcbf29ce484222325
    for byte in data:
        value = ((value ^ byte) * 0x100000001b3) & 0xffffffffffffffff
    if value != 0x5cf57e5162041767:
        raise RuntimeError(f"installed golden hash {value:016x}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/release/byond-dmb.exe")
    parser.add_argument("--skip-compile", action="store_true")
    args = parser.parse_args()
    env = dict(os.environ, RUSTYOND_BRIDGE="1", RUSTYOND_BRIDGE_DISABLE="",
               RUSTYOND_JOB_LATENCY="2", RUSTYOND_JOBS="0")
    if not args.skip_compile:
        dm = Path(os.environ.get("BYOND_BIN", r"C:\Program Files (x86)\BYOND\bin")) / "dm.exe"
        output = run([dm, "planet_bridge.dme"], env)
        if "0 errors" not in output:
            raise RuntimeError(output)
    cmd = [args.runtime.resolve(), "planet_bridge.dmb", "--auto", "--boot-max-rss-mib", "256",
           "--boot-wall-limit", "30"]
    mapping = run(cmd, env)
    procs = [re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", mapping)[1]
             for name in ("start_planet", "finish_planet")]
    hashes = []
    for workers in (0, 4):
        output = run([*cmd, "--quiet", "--jobs", str(workers), "--exec-seq", ",".join(procs),
                      "--exec-seq-until", "done:"], env)
        grid = re.search(r"PLANET grid=([abcd]{256})\b", output)
        done = re.search(r" -> done:ok ([0-9a-f]{16}) \(tag 0x06\)", output)
        if not grid or not done or " -> started (tag 0x06)" not in output:
            raise RuntimeError(output)
        check_installed_cells(grid[1])
        hashes.append(done[1])
        print(f"PASS workers={workers} hash={done[1]} installed golden=5cf57e5162041767", flush=True)
    if hashes[0] != hashes[1]:
        raise RuntimeError(f"worker-dependent result: {hashes}")


if __name__ == "__main__":
    main()
