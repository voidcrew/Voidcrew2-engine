"""Compare one isolated headless client's decoded wire picture with picture.dme.

Compile the adjacent picture.dme with DreamMaker first. Pass the resulting DMB,
a server executable of any revision, and a load-client with --picture support.
A run uses one loopback socket and leaves server logs and a JSON receipt in --out.
"""
import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tools" / "scripts"))
import winproc


def checks(rows):
    result = {}
    expected = [
        ("login", [7, 8, 1], "picture lower floor"),
        ("overmap-eye", [27, 8, 2], "picture upper grid"),
        ("lower", [27, 8, 1], "picture lower floor"),
    ]
    result["marker_order"] = [row["marker"] for row in rows] == [e[0] for e in expected]
    for row in rows:
        mark = row["marker"]
        spec = next((e for e in expected if e[0] == mark), None)
        if not spec:
            continue
        _, eye, floor = spec
        defs = row["appearances"]

        def look_name(look):
            return (defs.get(str(look)) or {}).get("name", "")

        cells = {(c["x"], c["y"], c["z"]): c for c in row["cells"] if c["in_bounds"]}
        expected_cells = {(eye[0] + dx, eye[1] + dy, eye[2]) for dx in range(-2, 3) for dy in range(-2, 3)}
        result[mark + "_decoded"] = not row["decode_errors"]
        result[mark + "_eye"] = row["eye"] == eye
        result[mark + "_footprint"] = set(cells) == expected_cells
        badge = [s for s in row["screen"] if look_name(s["appearance"]).endswith("picture badge")]
        result[mark + "_hud"] = len(badge) == 1 and badge[0]["overlay_count"] == 1
        missing, wrong = [], []
        for coord in sorted(expected_cells):
            cell = cells.get(coord)
            if not cell or cell["appearance"] is None:
                missing.append(coord)
                continue
            name = floor
            if coord == (28, 8, 1):
                name = "picture lower witness"
            elif coord == (28, 8, 2):
                name = "picture opening"
            if not look_name(cell["appearance"]).endswith(name):
                wrong.append({"coord": coord, "expected": name, "received": look_name(cell["appearance"])})
        result[mark + "_missing_cells"] = missing
        result[mark + "_wrong_cells"] = wrong
        if mark == "overmap-eye":
            hole = cells.get((28, 8, 2), {})
            result["below_link"] = hole.get("below_mimic") is True
            result["below_appearance"] = look_name(hole.get("below_appearance")).endswith("picture lower witness")
            centre = cells.get(tuple(eye), {})
            result["camera_movable"] = any(look_name(o["appearance"]).endswith("picture camera")
                                           for o in centre.get("movables", []))
    return result


def run(args):
    server, client, dmb = (p.resolve(strict=True) for p in (args.server, args.client, args.dmb))
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    if any(out.iterdir()):
        raise ValueError(f"use an empty output directory: {out}")
    env = dict(os.environ, RUSTYOND_TILES="all", TMPDIR=str(out), TMP=str(out), TEMP=str(out))
    serve = [sys.executable, "-I", str(REPO / "tools" / "scripts" / "serve.py")]
    idle = out / "idle.txt"
    idle.write_text("idle 60\n", encoding="utf8")
    pidfile = out / "rustyond-serve" / f"{args.port}.json"
    try:
        winproc.run([*serve, "start", "--engine", "ours", "--dmb", str(dmb), "--exe", str(server),
                     "--bind-address", "127.0.0.1", "--port", str(args.port),
                     "--max-sec", "45", "--wait-sec", "15", "--",
                     "--boot-max-rss-mib", "512", "--boot-wall-limit", "45"], env=env, check=True)
        address = f"127.0.0.1:{args.port}"
        pictures = out / "picture.ndjson"
        with (out / "client.jsonl").open("wb") as stdout, (out / "client.err").open("wb") as stderr:
            client_run = winproc.run([str(client), "load-client", "--connect", address, "--clients", "1",
                                     "--script", str(idle), "--picture", str(pictures), "--duration", "6"],
                                    env=env, stdout=stdout, stderr=stderr, timeout=18)
        rows = [json.loads(line) for line in pictures.read_text(encoding="utf8").splitlines()] if pictures.exists() else []
        results = checks(rows)
        failed = [name for name, value in results.items()
                  if (bool(value) if isinstance(value, list) else value is not True)]
        receipt = {"server": str(server), "client": str(client), "dmb": str(dmb), "port": args.port,
                   "client_exit": client_run.returncode, "checks": results, "failed": failed}
        (out / "result.json").write_text(json.dumps(receipt, indent=2), encoding="utf8")
        print(json.dumps(receipt, separators=(",", ":")), flush=True)
        return int(bool(failed) or client_run.returncode != 0)
    finally:
        # This run has an exclusive, initially empty serve.py state directory.
        if pidfile.exists():
            winproc.run([*serve, "stop", "--port", str(args.port)], env=env, check=True)


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("server", "client", "dmb", "out"):
        p.add_argument("--" + name, type=Path, required=True)
    p.add_argument("--port", type=int, required=True)
    args = p.parse_args()
    if not 1 <= args.port <= 65535:
        p.error("port must be 1..65535")
    sys.exit(run(args))
