"""Check identical DM results on the parent and in both column modes and turf stores."""
import argparse
import os
from pathlib import Path
import subprocess

HERE = Path(__file__).resolve().parent
EXPECTED = {
    "T1": "13|27|13",
    "T2": "8|1|1|1|1",
    "T3": "override|1|255",
    "T4": "1|1|/datum/sample|3|basalt-4",
    "T5": "99|3.25|b|1|0|11",
    "T6": "variant-2|variant-2",
    "T7": "3|13|2|1",
    "T8": "overflow|0|9",
    "T9": "1|0",
    "T10": "9 matched",
}


def check(exe, tiles, bound):
    env = dict(os.environ, RUSTYOND_TILES=tiles, WP33_BIND=str(int(bound)),
               RUSTYOND_BRIDGE="1", RUSTYOND_BRIDGE_DISABLE="")
    command = [exe.resolve(), "varbind.dmb", "--auto", "--quiet", "--boot",
               "--boot-max-rss-mib", "256", "--boot-wall-limit", "30"]
    result = subprocess.run(command, cwd=HERE, env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=40,
                            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    output = result.stdout.decode("utf-8", errors="replace")
    rows = {}
    for line in output.splitlines():
        if line.startswith("VARBIND "):
            key, value = line.removeprefix("VARBIND ").split("=", 1)
            if key in rows:
                raise RuntimeError(f"duplicate result {key}")
            rows[key] = value
    expected = dict(EXPECTED)
    if bound:
        expected["setup"] = "1,10,10,10,1,0,912,1"
    if result.returncode or rows != expected:
        raise RuntimeError(f"{exe.name} tiles={tiles} bound={bound} exit={result.returncode}\n"
                           f"expected {expected}\n{output}")
    print(f"PASS {exe.name} tiles={tiles} bound={bound} ({len(rows)} rows)", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, required=True)
    parser.add_argument("--parent", type=Path)
    args = parser.parse_args()
    for tiles in ("off", "all"):
        if args.parent:
            check(args.parent, tiles, False)
        for bound in (False, True):
            check(args.runtime, tiles, bound)


if __name__ == "__main__":
    main()
