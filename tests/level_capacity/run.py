"""Compile or run one pass of the headless level capacity probe under the corresponding gate."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
WORK = ROOT / "target" / "level-capacity"
SIDES = (255, 510, 1020)
NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)


def compile_maps(dm):
    WORK.mkdir(parents=True, exist_ok=True)
    for size in (1, *SIDES):
        dme = WORK / f"side{size}.dme"
        include = os.path.relpath(HERE / "capacity.dme", WORK).replace("\\", "/")
        dme.write_text(f'#define MAP_SIDE {size}\n#include "{include}"\n', encoding="ascii")
        result = subprocess.run([dm, dme.name], cwd=WORK, capture_output=True,
                                creationflags=NO_WINDOW, timeout=60)
        print(result.stdout.decode(errors="replace"), flush=True)
        result.check_returncode()
        if not dme.with_suffix(".dmb").is_file():
            raise RuntimeError(f"missing {dme.stem}.dmb")


def cases():
    yield "limits", 1, 1, 0
    for size in SIDES:
        yield "growth", size, 1, 0
        for mode in ("image", "bound", "simple"):
            yield mode, size, 1, 0
    for chunk in (64, 128):
        for workers in (1, 4, 8):
            yield "chunk", 1020, workers, chunk


def run(args, case, head):
    mode, side, workers, chunk = case
    key = f"{mode}-{side}-{workers}-{chunk}"
    size = 1 if mode in ("growth", "limits") else side
    command = [str(args.runtime.resolve()), f"side{size}.dmb", "--auto", "--quiet",
               "--boot", "--serve", "100000000", "--jobs", str(workers),
               "--boot-wall-limit", "240", "--boot-max-rss-mib", "768"]
    env = dict(os.environ, RUSTYOND_TILES="all", RUSTYOND_BRIDGE="1", RUSTYOND_BRIDGE_TEST="1",
               PROBE_MODE=mode, PROBE_SIDE=str(side), PROBE_WORKERS=str(workers), PROBE_CHUNK=str(chunk))
    print(key, "starting", flush=True)
    start = time.monotonic()
    path = args.out / (key + ".log")
    with path.open("wb") as log:
        p = subprocess.run(command, cwd=WORK, env=env, stdout=log, stderr=subprocess.STDOUT,
                           stdin=subprocess.DEVNULL, timeout=260, creationflags=NO_WINDOW)
    lines = path.read_text(errors="replace").splitlines()
    samples = [json.loads(s.split("LEVEL-SAMPLE ", 1)[1]) for s in lines if s.startswith("LEVEL-SAMPLE ")]
    boot = [json.loads(s[14:]) for s in lines if s.startswith("BOOT-PROGRESS ")]
    notes = [s for s in lines if "PROBE " in s]
    ok = p.returncode == 0 and any("PROBE PASS" in s for s in notes) and not any(
        "PROBE FAIL" in s or "runtime error:" in s.lower() for s in lines)
    record = dict(head=head, mode=mode, size=side, workers=workers, chunk=chunk, exit=p.returncode,
                  seconds=time.monotonic()-start, ok=ok, samples=samples, notes=notes,
                  ready_ms=next((b["wall_seconds"]*1000 for b in boot if b["phase"]=="probe_ready"), None))
    (args.out / (key + ".json")).write_text(json.dumps(record, indent=2)+"\n")
    print(key, "PASS" if ok else "FAIL", f'{record["seconds"]:.2f}s', notes[-2:], flush=True)
    return ok


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compile", type=Path, metavar="DM")
    parser.add_argument("--runtime", type=Path, default=ROOT/"target/release/byond-dmb.exe")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--only", help="regex on mode-side-workers-chunksize")
    args = parser.parse_args()
    if args.compile:
        compile_maps(args.compile)
        return
    if not args.out:
        parser.error("--out is required to run")
    args.out.mkdir(parents=True, exist_ok=True)
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    selected = [c for c in cases() if not args.only or re.search(args.only, "-".join(map(str,c)))]
    if not selected:
        parser.error("--only matched no cases")
    results = [run(args, case, head) for case in selected]
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    main()
