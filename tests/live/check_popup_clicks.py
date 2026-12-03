"""Run the two-deck click fixture on loopback and compare its DM and socket observations.

Compile popup_clicks.dme first. Use --stock with the installed dd.exe, or pass
--server with a RustDream executable. For a DMB built with -DSTART_CLOSED,
also supply --start-closed. Run the script under the small-world gate.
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
sys.path.insert(0, str(ROOT / "tools/scripts"))
import winproc

STAGES = ["initial", "shift-only", "disabled", "disabled-again", "restored", "map-menu", "ready"]
MENU_DISABLED = 0x10000000
CONTROL_CHANGES = {
    "shift-only": [("mapwindow.map", "right-click=true"), ("ShiftUp", "is-disabled=false"),
                   ("Shift", "is-disabled=false")],
    "map-menu": [("mapwindow.map", "right-click=false"), ("default.Shift", "is-disabled=true"),
                 ("default.ShiftUp", "is-disabled=true")],
}


def read_rows(path):
    return [json.loads(line) for line in path.read_text(encoding="utf8").splitlines()] if path.is_file() else []


def check(pictures, events, start_closed):
    stages = STAGES + [f"click-{i}" for i in range(1, 7)]
    dm = [event for event in events if "marker" in event]
    clicks = [event for event in events if "click" in event]
    checks = {
        "all_client_markers": [row["marker"] for row in pictures] == stages,
        "all_dm_markers": [row["marker"] for row in dm] == stages,
        "six_inputs": len(clicks) == 6,
    }
    by_stage = {row["marker"]: row for row in pictures}
    state = None
    observed = []
    expected_menu = [not start_closed, not start_closed, False, False, True, True, False] + [False] * 6
    for i, stage in enumerate(stages):
        if stage not in by_stage:
            continue
        row = by_stage[stage]
        settings = row.get("mouse_settings", [])
        configurations = [s for s in settings if "format_flags" in s]
        for s in configurations:
            state = not bool(s["format_flags"] & MENU_DISABLED)
        checks[f"{stage}_menu"] = state == expected_menu[i]
        if stage in ("disabled", "disabled-again", "restored", "ready"):
            updates = int(stage in ("restored", "ready") or (stage == "disabled" and not start_closed))
            checks[f"{stage}_config_count"] = len(configurations) == updates
        target = next((cell for cell in row["cells"] if (cell["x"], cell["y"]) == (9, 8)), {})
        looks = row["appearances"]
        below = (looks.get(str(target.get("below_appearance"))) or {}).get("name", "")
        top = (looks.get(str(target.get("appearance"))) or {}).get("name", "")
        dm_stage = next((r for r in dm if r["marker"] == stage), {})
        observed.append({"marker": stage, "menus": state, "dm_menus": dm_stage.get("menus"), "eye": row["eye"], "settings": settings,
                         "decode_errors": row["decode_errors"], "tile": top, "below": below})
        if stage == "click-2":
            checks["projected_lower_tile"] = target.get("below_mimic") is True and below.endswith("fixture deck")
        if stage in CONTROL_CHANGES:
            controls = [(s["control"], s["setting"]) for s in settings if "control" in s]
            checks[f"{stage}_winset_order"] = controls == CONTROL_CHANGES[stage]
    checks["dm_menu_values"] = [r["menus"] for r in dm] == [int(v) for v in expected_menu]
    for i, click in enumerate(clicks):
        if i >= 6:
            break
        expected_type = ["/turf/plating", "/turf/opening", "/turf/deck"][i // 2]
        button = ("left", "right")[i % 2]
        checks[f"input_{i + 1}"] = (
            click["click"] == i + 1 and click["type"] == click["loc_type"] == expected_type
            and (click["x"], click["y"]) == (9, 8) and click["z"] == click["loc_z"] == (2 if i < 4 else 1)
            and click["control"] == "mapwindow.map" and click["button"] == button and click[button] == "1"
            and click["icon_x"] == click["icon_y"] == "16")
    return checks, observed, clicks


def run(args):
    client, dmb = (p.resolve(strict=True) for p in (args.client, args.dmb))
    server = (Path(os.environ.get("BYOND_BIN", "C:/Program Files (x86)/BYOND/bin")) / "dd.exe"
              if args.stock else args.server.resolve(strict=True))
    supervisor = [sys.executable, "-I", str(ROOT / "tools/scripts/serve.py")]
    with tempfile.TemporaryDirectory(prefix="popup-clicks-", dir=dmb.parent) as temp:
        tmp = Path(temp)
        for ext in (".dmb", ".rsc", ".dmf"):
            source = dmb.with_suffix(ext)
            if source.is_file():
                shutil.copy2(source, tmp)
        env = dict(os.environ, TMP=str(tmp), TEMP=str(tmp), TMPDIR=str(tmp), RUSTYOND_TILES="all")
        actions = ["wait-picture ready"]
        for i in range(6):
            actions.extend([f"click 1 0 {('left', 'right')[i % 2]}", f"wait-picture click-{i + 1}"])
        script = tmp / "actions.txt"
        script.write_text("\n".join([*actions, "idle 120", ""]), encoding="ascii")
        picture = tmp / "picture.ndjson"
        start = [*supervisor, "start", "--dmb", str(tmp / dmb.name), "--port", str(args.port),
                 "--bind-address", "127.0.0.1", "--max-sec", "25", "--wait-sec", "10", "--discard-server-output"]
        if args.stock:
            start.extend(["--engine", "dd"])
        else:
            start.extend(["--engine", "ours", "--exe", str(server), "--", "--boot-max-rss-mib", "512",
                          "--boot-wall-limit", "25"])
        try:
            winproc.run(start, env=env, check=True)
            observer = winproc.run([str(client), "load-client", "--connect", f"127.0.0.1:{args.port}",
                                    "--clients", "1", "--duration", "11", "--script", str(script),
                                    "--picture", str(picture)], capture_output=True, env=env, timeout=18)
        finally:
            if (tmp / "rustyond-serve" / f"{args.port}.json").is_file():
                winproc.run([*supervisor, "stop", "--port", str(args.port)], env=env, check=True)
        checks, observations, clicks = check(read_rows(picture), read_rows(tmp / "popup_truth.ndjson"), args.start_closed)
        checks["observer_exit"] = observer.returncode == 0
    receipt = dict(checks=checks, observations=observations, clicks=clicks, stock=args.stock,
                   start_closed=args.start_closed)
    for label, path in (("server", server), ("observer", client), ("dmb", dmb)):
        receipt[label + "_sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
    args.out.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf8")
    failed = [k for k, v in checks.items() if not v]
    print(f"{len(clicks)} clicks, {len(observations)} picture markers, failed {failed}", flush=True)
    return int(bool(failed))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    which = p.add_mutually_exclusive_group(required=True)
    which.add_argument("--stock", action="store_true")
    which.add_argument("--server", type=Path)
    p.add_argument("--start-closed", action="store_true")
    for name in ("dmb", "client", "out"):
        p.add_argument("--" + name, type=Path, required=True)
    p.add_argument("--port", type=int, required=True)
    sys.exit(run(p.parse_args()))
