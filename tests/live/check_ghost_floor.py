"""Compare a clicked HUD control on two levels with the fixture's DM screen list.

Compile ghost_floor.dme, pass the DMB and a --picture capable observer, and
run under the small-world gate. Only the per-marker observations are retained.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "scripts"))
import winproc


def rows(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf8").splitlines() if line.strip()]


def compare(pictures, truth):
    markers = ["before", "down_first", "down_later", "up_first", "up_later"]
    checks = {"socket_marker_order": [p["marker"] for p in pictures] == markers,
              "dm_marker_order": [p["marker"] for p in truth] == markers}
    observations = []
    for picture, expected, z in zip(pictures, truth, [2, 1, 1, 2, 2]):
        members = picture["screen"]
        buttons = []
        for member in members:
            look = picture["appearances"].get(str(member["appearance"])) or {}
            if look.get("name", "").endswith("change floor"):
                buttons.append({field: look[field] for field in ("screen_loc", "icon_state", "plane")})
        checks[picture["marker"]] = (
            not picture["decode_errors"] and expected["marker"] == picture["marker"]
            and picture["eye"] == [8, 8, z] and expected["z"] == z
            and len(members) == expected["count"] == 1 and expected["index"] == 1
            and buttons == [{field: expected[field] for field in ("screen_loc", "icon_state", "plane")}])
        observations.append({"marker": picture["marker"], "eye": picture["eye"], "socket_count": len(members),
                             "socket_button": buttons, "dm": expected, "decode_errors": picture["decode_errors"]})
    return checks, observations


def run(args):
    observer = args.client.resolve(strict=True)
    server = args.server.resolve(strict=True)
    stock = server.name.lower() == "dd.exe"
    dmb = args.dmb.resolve(strict=True)
    # The compiled fixture writes its own truth file alongside its DMB.
    with tempfile.TemporaryDirectory(prefix="ghost-floor-", dir=dmb.parent) as tmp:
        tmp = Path(tmp)
        for source in (dmb, dmb.with_suffix(".rsc")):
            shutil.copy2(source, tmp)
        env = dict(os.environ, TEMP=str(tmp), TMP=str(tmp), TMPDIR=str(tmp), RUSTYOND_TILES="all")
        if stock:
            env["BYOND_BIN"] = str(server.parent)
        supervisor = [sys.executable, "-I", str(ROOT / "tools/scripts/serve.py")]
        script = tmp / "actions.txt"
        script.write_text("wait-picture before\nclick-screen 24 8 change floor\nwait-picture down_later\n"
                          "click-screen 24 24 change floor\nidle 120\n", encoding="utf8")
        picture = tmp / "picture.ndjson"
        try:
            command = [*supervisor, "start", "--engine", "dd" if stock else "ours", "--exe", str(server),
                       "--dmb", str(tmp / dmb.name), "--port", str(args.port), "--bind-address", "127.0.0.1",
                       "--max-sec", "25", "--wait-sec", "10", "--discard-server-output"]
            if not stock:
                command.extend(["--", "--boot-max-rss-mib", "512", "--boot-wall-limit", "25"])
            winproc.run(command, check=True, env=env)
            client = winproc.run([str(observer), "load-client", "--connect", f"127.0.0.1:{args.port}",
                                  "--clients", "1", "--duration", "6", "--script", str(script),
                                  "--picture", str(picture)], capture_output=True, env=env, timeout=12)
        finally:
            if (tmp / "rustyond-serve" / f"{args.port}.json").exists():
                winproc.run([*supervisor, "stop", "--port", str(args.port)], env=env, check=True)
        checks, observations = compare(rows(picture), rows(tmp / "ghost_floor_truth.ndjson"))
        checks["observer_exit"] = client.returncode == 0
        receipt = {"server_sha256": hashlib.sha256(server.read_bytes()).hexdigest(),
                   "observer_sha256": hashlib.sha256(observer.read_bytes()).hexdigest(),
                   "dmb_sha256": hashlib.sha256(dmb.read_bytes()).hexdigest(),
                   "checks": checks, "observations": observations}
        args.out.write_text(json.dumps(receipt, indent=2), encoding="utf8")
        print(json.dumps(checks))
        return int(not all(checks.values()))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for opt in ("client", "server", "dmb", "out"):
        parser.add_argument("--" + opt, type=Path, required=True)
    parser.add_argument("--port", type=int, required=True)
    sys.exit(run(parser.parse_args()))
