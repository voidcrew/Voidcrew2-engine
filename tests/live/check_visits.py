"""A first join against two kinds of return, message by message.

One headless player joins the visits fixture, quits and comes back the way DreamSeeker's
Reconnect does (visit 2), then connects again while that link is still open (visit 3). The
load client records every frame of each visit; this check requires each category of the
return (resources, interface, browser, verbs, eye, map, HUD ...) to carry the messages the
first join carried, in the same order, and the three wire pictures to be the same scene.

Compile tests/live/visits.dme in a scratch folder first (the gate's cargo slot), then run
this under the small-world gate:

    python tests/live/check_visits.py --server EXE --client EXE --dmb SCRATCH/visits.dmb \
        --work NEW_FOLDER --port 30890 --out receipt.json [--stock]

`--stock` serves the fixture with dd.exe instead: the reference for what a returning client
is sent. Page scripts and rendered chat still need a real browser.
"""
import argparse
import hashlib
import json
import os
import shutil
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/scripts"))
sys.path.insert(0, str(ROOT / "tests/tools"))
import compare_visits
import winproc

# Seconds each visit is given before the next begins, and the part of it that is compared.
VISIT = 3.0
WINDOW = 2.5
SCRIPT = f"""idle {VISIT}
picture first
reconnect
idle {VISIT}
picture after-quit
replace
idle {VISIT}
picture after-replace
idle 60
"""
# Not part of what a join restores: the handshake, keepalives, timing echoes and the close.
IGNORED = {"link"}
# Sent on a timer of its own, so its place among the other categories moves from visit to
# visit. Its messages are still compared; only the cross-category order leaves it out.
PERIODIC = {"stat"}


def scene(row):
    """What a player would see in one wire picture, without ids that differ per link."""
    looks = row["appearances"]

    def look(obj, key="appearance"):
        return looks.get(str(obj.get(key))) or {}

    cells = [c for c in row["cells"] if c["in_bounds"]]
    return {
        "eye": row["eye"], "view": row["view"], "explicit_eye": row["explicit_eye"],
        "cells": sorted([c["x"], c["y"], look(c).get("name"), look(c).get("icon_state")] for c in cells),
        "movables": sorted([c["x"], c["y"], look(m).get("name")] for c in cells for m in c["movables"]),
        "hud": sorted([look(h).get("name"), look(h).get("plane"), look(h).get("render_target"),
                       look(h).get("render_source"), look(h).get("screen_loc"), h.get("overlay_count")]
                      for h in row["screen"]),
        "missing_cells": row["missing_cells"], "unresolved": sum(v is None for v in looks.values()),
        "decode_errors": row["decode_errors"],
    }


def order(rows):
    """The categories in arrival order, without the ignored and the timer-driven ones."""
    return [c for c, _ in compare_visits.runs([r for r in rows if r["category"] not in IGNORED | PERIODIC])]


def run(a):
    work = a.work.resolve()
    work.mkdir(parents=True)
    for suffix in (".dmb", ".rsc", ".dmf"):
        source = a.dmb.with_suffix(suffix)
        if source.is_file():
            shutil.copyfile(source, work / ("visits" + suffix))
    env = dict(os.environ, TMP=str(work), TEMP=str(work), TMPDIR=str(work), RUSTYOND_TILES="all")
    serve = [sys.executable, "-IB", str(ROOT / "tools/scripts/serve.py")]
    script = work / "visits-script.txt"
    script.write_text(SCRIPT, encoding="ascii")
    sequence, pictures, log = work / "sequence.jsonl", work / "pictures.ndjson", work / "client.ndjson"
    wall = int(VISIT * 3 + 20)
    client_exit = None
    try:
        engine = ["--engine", "dd"] if a.stock else ["--engine", "ours", "--exe", str(a.server)]
        limits = [] if a.stock else ["--", "--boot-max-rss-mib", "2048", "--boot-wall-limit", str(wall + 15)]
        winproc.run([*serve, "start", *engine, "--dmb", str(work / "visits.dmb"), "--bind-address", "127.0.0.1",
                     "--port", str(a.port), "--max-sec", str(wall + 15), "--wait-sec", "15",
                     "--discard-server-output", *limits], env=env, check=True)
        with log.open("wb") as out:
            client = winproc.popen([str(a.client), "load-client", "--connect", f"127.0.0.1:{a.port}",
                                    "--clients", "1", "--duration", str(VISIT * 3 + 2), "--script", str(script),
                                    "--picture", str(pictures), "--sequence", str(sequence)],
                                   env=env, stdout=out, stderr=out)
            try:
                client_exit = client.wait(timeout=wall)
            finally:
                if client.poll() is None:
                    client.kill()  # our own child, by handle
                    client.wait(5)
    finally:
        if (work / "rustyond-serve" / f"{a.port}.json").exists():
            winproc.run([*serve, "stop", "--port", str(a.port)], env=env, check=True)

    rows = [json.loads(line) for line in log.read_bytes().splitlines() if line.startswith(b"{")]
    events_file = work / "visit-events.txt"
    events = events_file.read_text("utf8").splitlines() if events_file.exists() else []
    visits = compare_visits.load(sequence) if sequence.exists() else {}
    comparisons = {}
    for other in (2, 3):
        if 1 in visits and other in visits:
            first = compare_visits.received(visits[1], WINDOW)
            later = compare_visits.received(visits[other], WINDOW)
            report = compare_visits.compare(first, later, False, IGNORED)
            comparisons[str(other)] = {
                "frames": [len(first), len(later)],
                "differing": [name for name, entry in report.items() if entry["verdict"] != "same"],
                "categories": report,
                "category_order_same": order(first) == order(later),
            }
    scenes = {}
    if pictures.exists():
        for line in pictures.read_text("utf8").splitlines():
            row = json.loads(line)
            scenes[row["marker"]] = scene(row)
    ends = {str(n): [e["detail"] for e in v["events"] if e["event"] == "end"] for n, v in visits.items()}
    first_scene = scenes.get("first")
    checks = {
        "client_finished": client_exit == 0,
        "three_visits": sorted(visits) == [1, 2, 3],
        "same_mob_returned": [e.split()[:3] for e in events] == [["joined", str(i), str(i)] for i in (1, 2, 3)],
        "stayed_in_place": all(e.split()[3:] == ["5,5", "1"] for e in events) and len(events) == 3,
        "quit_acknowledged": any("reason Some(0)" in d for d in ends.get("1", [])),
        "replaced_link_ended": any("reason Some(3)" in d for d in ends.get("2", [])),
        "return_after_quit_matches": comparisons.get("2", {}).get("differing") == []
                                     and comparisons["2"]["category_order_same"],
        "return_over_live_link_matches": comparisons.get("3", {}).get("differing") == []
                                         and comparisons["3"]["category_order_same"],
        "first_scene_complete": bool(first_scene) and len(first_scene["hud"]) == 3 and len(first_scene["cells"]) == 35
                                and not first_scene["missing_cells"] and not first_scene["unresolved"]
                                and not first_scene["decode_errors"],
        "same_scene_after_quit": bool(first_scene) and scenes.get("after-quit") == first_scene,
        "same_scene_after_replace": bool(first_scene) and scenes.get("after-replace") == first_scene,
    }
    receipt = {
        "engine": "dd.exe" if a.stock else a.server.name,
        "hashes": {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in (a.server, a.client, a.dmb) if p.is_file()},
        "window_seconds": WINDOW, "ignored_categories": sorted(IGNORED), "unordered_categories": sorted(PERIODIC),
        "client_exit": client_exit,
        "client_disconnects": [r["reason"] for r in rows if r.get("event") == "disconnect"],
        "visit_ends": ends, "dm_events": events, "comparisons": comparisons, "scenes": scenes, "checks": checks,
    }
    a.out.write_text(json.dumps(receipt, indent=1) + "\n", encoding="utf8")
    for other, entry in comparisons.items():
        print(f"visit 1 against visit {other}: " + ("every category matches" if not entry["differing"]
                                                   else "differs in " + ", ".join(entry["differing"])))
        for name, cat in entry["categories"].items():
            print(f"  {name:<16}{cat['first']:>5}{cat['other']:>5}  {cat['verdict']}")
            for side in ("only_first", "only_other"):
                for text, count in cat[side][:8]:
                    print(f"      {side.replace('_', ' ')}: {count} x {text[:140]}")
    print(json.dumps(checks))
    print("Page scripts and rendered chat require a real browser.")
    return int(not all(checks.values()))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for opt in ("server", "client", "dmb", "work", "out"):
        p.add_argument("--" + opt, type=Path, required=True)
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--stock", action="store_true", help="serve the fixture with dd.exe")
    sys.exit(run(p.parse_args()))
