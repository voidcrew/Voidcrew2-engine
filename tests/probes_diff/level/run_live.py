"""Check a rectangle refresh on an already connected stock client, on a hidden desktop."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import time

from PIL import Image

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
sys.path.insert(0, str(ROOT / "tools" / "vc"))
from measurements import kill_children_on_exit


def green(path):
    with Image.open(path) as image:
        return sum(n for n, (r, g, b) in image.convert("RGB").getcolors(image.width * image.height)
                   if g > 120 and r < g // 4 and b < g // 4)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--runtime", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--port", type=int, required=True)
    args = p.parse_args()
    kill_children_on_exit()
    args.out.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, TEMP=str(args.out.resolve()), TMP=str(args.out.resolve()),
               RUSTYOND_TILES="all", RUSTYOND_BRIDGE="1", RUSTYOND_BRIDGE_TEST="1", LEVEL_LIVE="1")
    def run(cmd, timeout=45):
        proc = subprocess.run(cmd, env=env, cwd=ROOT, stdin=subprocess.DEVNULL, capture_output=True,
                              text=True, errors="replace", timeout=timeout, creationflags=subprocess.CREATE_NO_WINDOW)
        if proc.returncode:
            raise RuntimeError(proc.stdout + proc.stderr)
        return proc.stdout
    serve = [sys.executable, "-I", ROOT / "tools/scripts/serve.py"]
    kit = ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", ROOT / "tests/live/seeker.ps1",
           "-Desktop", f"rustyond-level-{args.port}", "-Title", "Level Commit Test"]
    port = str(args.port)
    run([*serve, "start", "--engine", "ours", "--exe", args.runtime.resolve(), "--dmb", HERE / "level.dmb",
         "--port", port, "--max-sec", "120", "--", "--boot-max-rss-mib", "512", "--boot-wall-limit", "120"])
    pid = None
    try:
        launched = run([*kit, "-Action", "start", "-Port", port, "-WaitSec", "25"])
        pid = re.search(r"\(pid (\d+)\)", launched)[1]
        client = [*kit, "-ClientPid", pid]
        log = args.out / "rustyond-serve" / (port + ".err")
        run([*kit, "-Action", "waitlog", "-Log", log, "-Pattern", "world burst sent", "-WaitSec", "15"])
        before, after = (args.out / name for name in ("before.png", "after.png"))
        run([*client, "-Action", "shot", "-Out", before])
        baseline = green(before)
        run([*client, "-Action", "text", "-Text", "Repaint"])
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            run([*client, "-Action", "shot", "-Out", after])
            current = green(after)
            if current > baseline + 2048:
                break
        else:
            raise RuntimeError(f"no green patch after commit: before={baseline}, after={current}")
        run([*client, "-Action", "text", "-Text", "Land"])
        run([*kit, "-Action", "waitlog", "-Log", args.out / "rustyond-serve" / (port + ".out"),
             "-Pattern", "LEVEL LIVE standing on /turf/open/misc/dirt/dry", "-WaitSec", "12"])
        landed = args.out / "standing.png"
        run([*client, "-Action", "shot", "-Out", landed])
        standing = green(landed)
        if standing <= baseline + 2048:
            raise RuntimeError(f"committed floor disappeared on landing: {standing}")
        print(f"PASS hidden DreamSeeker {pid}, green pixels {baseline} -> {current}, standing {standing}")
    finally:
        try:
            if pid:
                run([*kit, "-ClientPid", pid, "-Action", "close"])
        finally:
            run([*serve, "stop", "--port", port])


if __name__ == "__main__":
    main()
