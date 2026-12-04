"""Compare text sent to a client before and after disconnect. Run under the probe gate."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

scripts = Path(__file__).resolve().parents[2] / "tools/scripts"
sys.path.insert(0, str(scripts))
import winproc


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, help="candidate binary (omit for stock DD)")
    parser.add_argument("--dmb", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.scratch.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.scratch) as directory:
        work = Path(directory)
        env = dict(os.environ, TEMP=directory, TMP=directory)
        dmb = Path(shutil.copy(args.dmb, work))
        if args.dmb.with_suffix(".rsc").exists():
            shutil.copy(args.dmb.with_suffix(".rsc"), work)
        ctl = [sys.executable, "-IB", scripts / "serve.py"]
        mode = ["--engine", "dd"]
        limits = []
        if args.server:
            mode = ["--engine", "ours", "--exe", args.server.resolve()]
            limits = ["--", "--boot-max-rss-mib", "512", "--boot-wall-limit", "42"]
        port = str(args.port)
        state = work / "rustyond-serve"
        events = work / "events.txt"

        def wait_for(event):
            deadline = time.monotonic() + 12
            while time.monotonic() < deadline:
                if events.exists() and event in events.read_text().splitlines():
                    return
                time.sleep(.05)
            raise RuntimeError(f"fixture did not record {event}")

        try:
            winproc.run([*ctl, "start", *mode, "--port", port, "--bind-address", "127.0.0.1",
                         "--dmb", dmb, "--wait-sec", "10", "--max-sec", "45", *limits],
                        check=True, env=env)
            wait_for("empty=1")
            if args.server:
                script = work / "idle.txt"
                script.write_text("idle 6\n")
                winproc.run([args.server.resolve(), "load-client", "--connect", f"127.0.0.1:{port}",
                             "--clients", "1", "--duration", "3", "--script", script], cwd=work,
                            env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            check=True, timeout=12)
                wait_for("connected")
                wait_for("detached=1")
        finally:
            if (state / f"{port}.json").exists():
                winproc.run([*ctl, "stop", "--port", port], check=True, env=env)
            # stop signals the process. The supervisor still owns its log
            # handle until it observes exit and writes the exit receipt.
            err = state / f"{port}.err"
            deadline = time.monotonic() + 5
            while err.exists() and b"[rustyond-supervisor]" not in err.read_bytes():
                if time.monotonic() >= deadline:
                    break
                time.sleep(.05)
        console = (state / f"{port}.out").read_bytes() + (state / f"{port}.err").read_bytes()
        expected = {"CHECK_BOOT_LOG": 1, "CHECK_EMPTY_CLIENT": 0, "CHECK_EMPTY_MOB": 0,
                    "CHECK_EMPTY_LIST": 0}
        if args.server:
            expected.update(CHECK_WORLD_LOG=1, CHECK_LIVE=0, CHECK_AFTER_DISCONNECT=0, CHECK_FORMATTED_1=0)
        counts = {key: console.count(key.encode("ascii")) for key in expected}
        result = {"events": events.read_text().splitlines(), "console": counts}
        args.out.write_text(json.dumps(result, indent=2) + "\n")
        print(result)
        return int(counts != expected)


if __name__ == "__main__":
    sys.exit(main())
