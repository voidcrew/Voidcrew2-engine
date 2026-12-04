"""Compare a clicked HUD control on two levels with the fixture's DM screen list.

Compile ghost_floor.dme, or ghost_rebuild.dme for --rebuild. Pass the DMB and
a --picture capable observer and run under the small-world gate.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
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


def compare_rebuild(pictures, events):
    markers = ["before", "move1", "move2", "move3", "move4", "removed", "restored",
               "churn125", "churn135", "after_churn", "replacement", "ready", "clicked"]
    depths = [3, 2, 1, 2, 3, 3, 3, 3, 3, 3, 3, 2, 1]
    fields = ("screen_loc", "icon_state", "plane", "layer", "alpha", "invisibility", "render_source", "render_target")
    truth = [event for event in events if "marker" in event]
    checks = {"socket_marker_order": [p["marker"] for p in pictures] == markers,
              "dm_marker_order": [p["marker"] for p in truth] == markers,
              "old_button_deleted": [e["deleted"] for e in events if "deleted" in e] == [1],
              "replacement_clicked": any(e.get("hit") == 2 and e.get("current") == 1 and e.get("to_z") == 1 for e in events)}
    report = []
    ids = {}
    dm_refs = {}
    for picture, dm, z in zip(pictures, truth, depths):
        marker = picture["marker"]
        if marker != dm["marker"]:
            break
        got = {}
        for node in picture["screen"]:
            look = picture["appearances"].get(str(node["appearance"])) or {}
            name = re.sub(r"[\ufffd\u00ff][\x01-\x1f]", "", look.get("name", ""))
            if name.startswith("swatch "):
                continue
            view = {f: look.get(f) for f in fields}
            view.update(alpha=(look.get("rgba") or [None] * 4)[3], appearance=node["appearance"],
                        ref=node["ref"], version=node["version"], crc32=look.get("body_crc32"), icon=look.get("icon"))
            got[name] = view
        expected = {member["name"]: member for member in dm["screen"]}
        match = got.keys() == expected.keys() and all(
            got[name][f] == (member.get(f) if f not in ("render_source", "render_target", "icon_state") else member.get(f) or "")
            for name, member in expected.items() for f in fields if name in got)
        count = len(picture["screen"])
        checks[marker] = (not picture["decode_errors"] and picture["eye"] == [8, 8, z] and z == dm["z"]
                          and count == dm["count"] and match and ("change floor" in expected) == (marker != "removed")
                          and dm["generation"] == (2 if marker in ("replacement", "ready", "clicked") else 1))
        if button := got.get("change floor"):
            ids[marker] = (button["ref"], button["version"], button["appearance"])
            checks[marker] = checks[marker] and button["icon"] not in (None, 65535)
        dm_refs[marker] = dm["ref"]
        report.append({"marker": marker, "eye": picture["eye"], "wire_count": count, "wire_controls": got, "dm": dm,
                       "highest_held_appearance": max((n["appearance"] for n in picture["screen"]), default=None),
                       "decode_errors": picture["decode_errors"]})
    checks["original_identity_survived_z_changes"] = (
        "before" in ids and all(ids.get(f"move{i}", ())[:2] == ids["before"][:2] for i in range(1, 5)))
    checks["replacement_has_32_bit_appearance"] = ids.get("replacement", (0, 0, 0))[2] > 65535
    checks["new_button_replaced_deleted_object"] = (
        "replacement" in dm_refs and "before" in dm_refs and dm_refs["replacement"] != dm_refs["before"])
    checks["replacement_identity_survived_click"] = (
        "replacement" in ids and ids.get("clicked", ())[:2] == ids["replacement"][:2])
    return checks, report


def run(args):
    observer = args.client.resolve(strict=True)
    server = args.server.resolve(strict=True)
    stock = server.name.lower() == "dd.exe"
    dmb = args.dmb.resolve(strict=True)
    # The compiled fixture writes its own truth file alongside its DMB.
    with tempfile.TemporaryDirectory(prefix="ghost-floor-", dir=dmb.parent) as tmp:
        tmp = Path(tmp)
        for source in (dmb, dmb.with_suffix(".rsc"), dmb.with_suffix(".dmf")):
            if not source.is_file():
                continue
            shutil.copy2(source, tmp)
        env = dict(os.environ, TEMP=str(tmp), TMP=str(tmp), TMPDIR=str(tmp), RUSTYOND_TILES="all")
        if stock:
            env["BYOND_BIN"] = str(server.parent)
        supervisor = [sys.executable, "-I", str(ROOT / "tools/scripts/serve.py")]
        script = tmp / "actions.txt"
        if args.rebuild:
            script.write_text("wait-picture ready\nclick-screen 24 8 change floor\nidle 120\n", encoding="utf8")
        else:
            script.write_text("wait-picture before\nclick-screen 24 8 change floor\nwait-picture down_later\n"
                              "click-screen 24 24 change floor\nidle 120\n", encoding="utf8")
        duration = 55 if args.rebuild else 6
        limit = str(duration + 19)
        picture = tmp / "picture.ndjson"
        try:
            command = [*supervisor, "start", "--engine", "dd" if stock else "ours", "--exe", str(server),
                       "--dmb", str(tmp / dmb.name), "--port", str(args.port), "--bind-address", "127.0.0.1",
                       "--max-sec", limit, "--wait-sec", "10", "--discard-server-output"]
            if not stock:
                command.extend(["--", "--boot-max-rss-mib", "512", "--boot-wall-limit", limit])
            winproc.run(command, check=True, env=env)
            client = winproc.run([str(observer), "load-client", "--connect", f"127.0.0.1:{args.port}",
                                  "--clients", "1", "--duration", str(duration), "--script", str(script),
                                  "--picture", str(picture)], capture_output=True, env=env, timeout=duration + 8)
        finally:
            if (tmp / "rustyond-serve" / f"{args.port}.json").exists():
                winproc.run([*supervisor, "stop", "--port", str(args.port)], env=env, check=True)
        if args.rebuild:
            events = rows(tmp / "hud_events.ndjson")
            checks, observations = compare_rebuild(rows(picture), events)
        else:
            checks, observations = compare(rows(picture), rows(tmp / "ghost_floor_truth.ndjson"))
        checks["observer_exit"] = client.returncode == 0
        receipt = {"server_sha256": hashlib.sha256(server.read_bytes()).hexdigest(),
                   "observer_sha256": hashlib.sha256(observer.read_bytes()).hexdigest(),
                   "dmb_sha256": hashlib.sha256(dmb.read_bytes()).hexdigest(),
                   "checks": checks, "observations": observations}
        if args.rebuild:
            receipt["events"] = [event for event in events if "marker" not in event]
        args.out.write_text(json.dumps(receipt, indent=2), encoding="utf8")
        print(json.dumps(checks))
        return int(not all(checks.values()))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for opt in ("client", "server", "dmb", "out"):
        parser.add_argument("--" + opt, type=Path, required=True)
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--rebuild", action="store_true", help="exercise the ghost_rebuild.dme lifecycle fixture")
    sys.exit(run(parser.parse_args()))
