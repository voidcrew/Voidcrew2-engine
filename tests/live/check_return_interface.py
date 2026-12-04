"""Check wire delivery and decoded map state on a clean disconnect and return.

Compile return_interface.dme in a temporary fixture directory first. Run under
the project's small-world gate. Each receipt retains only counts and fixed
fixture markers. Panel mounting and rendered chat require a real browser.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools/scripts"))
import winproc


def check_stream(raw, picture_path, visit):
    summary = next(json.loads(line) for line in raw.splitlines()
                   if line.startswith(b"{") and json.loads(line).get("event") == "summary")
    rx = summary["rx_by_kind"]
    frames = {name: rx.get(kind, {}).get("messages", 0) for name, kind in (
        ("skin", "0x00af"), ("winget", "0x00a9"), ("document", "0x0084"),
        ("browser_asset", "0x00fe"), ("verb", "0x0011"), ("stat", "0x006a"))}
    pictures = [json.loads(line) for line in picture_path.read_text("utf8").splitlines()]
    picture, = (row for row in pictures if row["marker"] == f"joined-{visit}")
    looks = picture["appearances"]
    name = lambda row: looks.get(str(row["appearance"]), {}).get("name", "")
    cells = [cell for cell in picture["cells"] if cell["in_bounds"]]
    return {
        "player_bound": summary["ready"] == 1 and summary["disconnects"] == 0,
        "browser_check": summary.get("browser_check"),
        "frames": frames,
        "picture": picture["marker"] == f"joined-{visit}" and not picture["decode_errors"],
        "floor_cells": sum(name(cell).endswith("return floor") for cell in cells),
        "eye": picture["eye"],
        "hud_badges": sum(name(obj).endswith("return badge") for obj in picture["screen"]),
        "reconnect_commands": sum(row.get("reconnect_commands", 0) for row in pictures),
    }


def observe(dmb, server, client, out, port):
    events = dmb.parent / "return-events.txt"
    env = dict(os.environ, TMP=str(out), TEMP=str(out), TMPDIR=str(out), RUSTYOND_TILES="all")
    supervisor = [sys.executable, "-I", str(REPO / "tools/scripts/serve.py")]
    script = out / "idle.txt"
    script.write_text("idle 60\n", encoding="ascii")
    visits = []
    try:
        winproc.run([*supervisor, "start", "--engine", "ours", "--exe", str(server),
                     "--dmb", str(dmb), "--bind-address", "127.0.0.1", "--port", str(port),
                     "--max-sec", "60", "--wait-sec", "12", "--discard-server-output", "--", "--boot-max-rss-mib", "512",
                     "--boot-wall-limit", "60"], check=True, env=env)
        for visit in (1, 2):
            picture = out / f"picture-{visit}.ndjson"
            result = winproc.run([str(client), "load-client", "--connect", f"127.0.0.1:{port}",
                                  "--clients", "1", "--duration", "4", "--script", str(script),
                                  "--picture", str(picture)], capture_output=True, timeout=12, env=env)
            if result.returncode:
                raise RuntimeError(f"observer {visit} exited {result.returncode}")
            visits.append(check_stream(result.stdout, picture, visit))
    finally:
        if (out / "rustyond-serve" / f"{port}.json").exists():
            winproc.run([*supervisor, "stop", "--port", str(port)], check=True, env=env)
    markers = events.read_text("utf8").splitlines()
    if not all(re.fullmatch(r"(joined [12] [12]|skin [12] [01]|(?:ready|document) [12]|command 1)", s) for s in markers):
        raise RuntimeError("unexpected fixture event")
    checks = {
        "same_mob_returned": "joined 1 1" in markers and "joined 2 2" in markers,
        "skin_replies": all(f"skin {i} 1" in markers for i in (1, 2)),
        "no_synthetic_browser_callbacks": not any(s.startswith(("ready ", "document ")) for s in markers),
        "browser_requires_native_check": all(v["browser_check"] == "requires_real_browser" for v in visits),
        "client_command": [v["reconnect_commands"] for v in visits] == [1, 0],
        "wire_interface_and_scene": all(v["player_bound"] and v["picture"] and all(v["frames"].values())
                                        and v["floor_cells"] == 9 and v["eye"] == [2, 2, 1]
                                        and v["hud_badges"] == 1 for v in visits),
    }
    return {"server_sha256": hashlib.sha256(server.read_bytes()).hexdigest(),
            "client_sha256": hashlib.sha256(client.read_bytes()).hexdigest(),
            "dmb_sha256": hashlib.sha256(dmb.read_bytes()).hexdigest(),
            "visits": visits, "markers": markers, "checks": checks}


def run(args):
    dmb, server, client = [p.resolve(strict=True) for p in (args.dmb, args.server, args.client)]
    with tempfile.TemporaryDirectory(prefix="return-interface-", dir=dmb.parent) as work:
        tmp = Path(work)
        for path in (dmb, dmb.with_suffix(".rsc"), dmb.with_suffix(".dmf")):
            shutil.copyfile(path, tmp / path.name)
        receipt = observe(tmp / dmb.name, server, client, tmp, args.port)
    args.out.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf8")
    print(json.dumps(receipt["checks"]))
    print("Panel mounting and rendered chat require a real browser.")
    return int(not all(receipt["checks"].values()))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for opt in ("dmb", "server", "client", "out"):
        parser.add_argument("--" + opt, type=Path, required=True)
    parser.add_argument("--port", type=int, required=True)
    sys.exit(run(parser.parse_args()))
