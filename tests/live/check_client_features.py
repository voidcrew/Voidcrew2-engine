"""Run the compiled client_features fixture under the probe gate, on loopback.

The real client uses the live kit's standard-user launcher. The observer sees
only server frame types and lengths after the game's first fixture marker.
All client-to-server traffic is forwarded without inspection.
"""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import struct
import subprocess
import sys
import threading
import time
import zlib

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/scripts"))
import winproc


def forward(source, dest):
    try:
        while chunk := source.recv(65536):
            dest.sendall(chunk)
    except OSError:
        pass
    finally:
        try:
            dest.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def observe(client, server_port, truth, frames, errors, withheld, stages=None):
    # Ignore the complete admission interval. The fixture sleeps before its
    # first small output record.
    try:
        with client, socket.create_connection(("127.0.0.1", server_port)) as server:
            threading.Thread(target=forward, args=(client, server), daemon=True).start()
            buf = bytearray()
            recording = False
            while chunk := server.recv(65536):
                blocked = (truth.parent / "withhold-desktop-output").exists()
                if not blocked:
                    client.sendall(chunk)
                if not recording:
                    if not truth.exists():
                        continue
                    recording = True
                buf.extend(chunk)
                while len(buf) >= 4:
                    typ, size = struct.unpack_from(">HH", buf)
                    header = 4
                    if (typ, size) == (0xa0, 6):
                        if len(buf) < 10:
                            break
                        typ, size = struct.unpack_from(">HI", buf, 4)
                        header = 10
                    if size > 1024 * 1024:
                        raise ValueError("frame alignment lost after fixture marker")
                    if len(buf) < header + size:
                        break
                    frames.append([typ, size])
                    if stages is not None:
                        rows = truth.read_bytes().splitlines()
                        if rows:
                            try:
                                label = json.loads(rows[-1])["stage"]
                            except (ValueError, KeyError):
                                label = "transition"
                            stages.setdefault(label, []).append([typ, size])
                    if blocked:
                        withheld.append([typ, size])
                    del buf[:header + size]
            if buf:
                errors.append("partial trailing frame")
    except (OSError, ValueError) as e:
        errors.append(type(e).__name__)


def run(a, *, actions_text=None, evaluate=None, after_launch=None):
    dmb = a.dmb.resolve(strict=True)
    directory = a.work.resolve()
    directory.mkdir(parents=True, exist_ok=False)
    for source in (dmb, dmb.with_suffix(".rsc"), dmb.parent / "popup_clicks.dmf"):
        shutil.copy2(source, directory)
    if a.offer:
        if a.headless or a.server:
            raise ValueError("--offer isolates one native stock offer")
        (directory / "transfer-mode.txt").write_bytes(a.offer.encode("ascii"))
    temp = directory / "temp"
    temp.mkdir()
    env = dict(os.environ, TEMP=str(temp), TMP=str(temp), TMPDIR=str(temp),
               WEBVIEW2_USER_DATA_FOLDER=str(directory / "browser"), RUSTYOND_TILES="all")
    serve = [sys.executable, "-B", str(ROOT / "tools/scripts/serve.py")]
    server = a.server.resolve(strict=True) if a.server else Path("C:/Program Files (x86)/BYOND/bin/dd.exe")
    start = [*serve, "start", "--dmb", str(directory / dmb.name), "--port", str(a.port),
             "--bind-address", "127.0.0.1", "--max-sec", "70", "--wait-sec", "12", "--discard-server-output"]
    if a.server:
        start += ["--engine", "ours", "--exe", str(server), "--", "--boot-max-rss-mib", "512", "--boot-wall-limit", "70"]
    else:
        start += ["--engine", "dd"]
    pid = None
    observer = None
    frames, errors, withheld = [], [], []
    stages = {} if evaluate else None
    truth = directory / "feature_values.ndjson"
    receipt = {"server_sha256": hashlib.sha256(server.read_bytes()).hexdigest(),
               "dmb_sha256": hashlib.sha256(dmb.read_bytes()).hexdigest(), "desktop": not bool(a.headless),
               "offer": a.offer, "expected_preload": a.preload}
    if a.headless:
        receipt["observer_sha256"] = hashlib.sha256(a.headless.read_bytes()).hexdigest()
    state = temp / "rustyond-serve" / f"{a.port}.json"
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", a.port + 1))
        listener.listen(1)
        listener.settimeout(.25)
        stop = threading.Event()
        connections = []

        def accept():
            while not stop.is_set():
                try:
                    client, _ = listener.accept()
                except TimeoutError:
                    continue
                thread = threading.Thread(target=observe, args=(client, a.port, truth, frames, errors, withheld, stages), daemon=True)
                connections.append(thread)
                thread.start()
        thread = threading.Thread(target=accept, daemon=True)
        try:
            winproc.run(start, check=True, env=env)
            receipt["world_pid"] = json.loads(state.read_text())["pid"]
            thread.start()
            addr = f"127.0.0.1:{a.port+1}"
            begin = time.monotonic()
            if a.headless:
                actions = directory / "actions.txt"
                steps = ["wait-picture idle", "open"]
                for marker, name in [("ftp-text", "feature-note.txt"), ("ftp-text-name", "path-name.txt"),
                                     ("ftp-file", "feature-note.txt"), ("ftp-file-name", "file-name.txt")]:
                    steps.extend(["wait-picture " + marker, "pull-first-packet " + name])
                steps.extend(["wait-picture run-file", "pull-first-packet feature-note.txt"])
                actions.write_text(actions_text or "\n".join([*steps, "idle 120", ""]), encoding="ascii")
                observer = winproc.popen([str(a.headless.resolve(strict=True)), "load-client", "--connect", addr,
                                          "--clients", "1", "--duration", "30", "--script", str(actions),
                                          "--picture", str(directory / "picture.ndjson")],
                                         env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                pid = observer.pid
            else:
                launch = winproc.run(["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File",
                                      str(ROOT / "tests/live/start_client.ps1"), "-Desktop", f"cf-{a.port}",
                                      "-Url", "byond://" + addr, "-WorkingDirectory", str(directory)],
                                     capture_output=True, text=True, env=env, timeout=30, check=True)
                pid = int(launch.stdout.strip())
            if after_launch:
                after_launch(pid, directory, receipt)
            while time.monotonic() - begin < 45 and winproc.alive(pid):
                if truth.exists() and '"done"' in truth.read_text():
                    time.sleep(.4)  # let the final output reach the socket
                    break
                time.sleep(.1)
            receipt["seconds"] = round(time.monotonic() - begin, 2)
        finally:
            if pid and winproc.alive(pid):
                winproc.kill(pid)
            if observer:
                observer.wait(timeout=5)
            if state.exists():
                winproc.run([*serve, "stop", "--port", str(a.port)], check=True, env=env)
            stop.set()
            if thread.ident is not None:
                thread.join(timeout=2)
            for connection in connections:
                connection.join(timeout=2)
            receipt["connections"] = len(connections)
            receipt.update(client_pid=pid, client_exited=pid is not None and not winproc.alive(pid),
                           world_exited=not winproc.alive(receipt.get("world_pid", 0)),
                           frames=frames, observer_errors=errors, withheld_frames=withheld,
                           values=[json.loads(s) for s in truth.read_text().splitlines()] if truth.exists() else [])
            pictures = directory / "picture.ndjson"
            snapshots = [json.loads(s) for s in pictures.read_text().splitlines()] if pictures.exists() else []
            if snapshots:
                receipt["received"] = [received(s) for s in snapshots]
            if stages is not None:
                receipt["stage_frames"] = stages
            receipt["checks"] = (evaluate or checks)(receipt, snapshots)
            a.out.write_text(json.dumps(receipt, indent=2) + "\n")
    print("stages", [r["stage"] for r in receipt["values"]], "server frame types", dict(Counter(t for t, _ in frames)))
    failed = [k for k, passed in receipt["checks"].items() if not passed]
    print("failed", failed)
    return int(bool(failed))


def received(snapshot):
    badges = snapshot.get("screen", [])
    looks = snapshot.get("appearances", {})
    ids = [snapshot.get("client_appearance"), *(b["appearance"] for b in badges)]
    parents = [looks.get(str(i)) or {} for i in ids]
    pointers = [p["appearance"] for parent in parents for p in parent.get("pointers", []) if "appearance" in p]
    return {"stage": snapshot["marker"], "screen": badges, "client_appearance": ids[0],
            "appearances": {i: looks.get(str(i)) for i in ids + pointers if i is not None},
            "events": snapshot.get("client_events", []), "settings": snapshot.get("mouse_settings", [])}


def checks(receipt, snapshots):
    dm = {r["stage"]: r["value"] for r in receipt["values"]}
    frames = Counter(t for t, _ in receipt["frames"])
    result = {"finished": "done" in dm, "framing": not receipt["observer_errors"],
              "processes_exited": receipt["world_exited"] and receipt["client_exited"],
              "control": [dm.get(s) for s in ("control-6", "control-initial", "control-compiled")] == [6, 0, 1],
              "initial_values": dm.get("initial-values") == [None, None, None],
              "panel": [dm.get("panel-on"), dm.get("panel-off")] == [1, 0],
              "upload_default": dm.get("upload") == [1, 1],
              "empty_sound_list": dm.get("sounds") == 0,
              "icon_flick_wire": frames[0x6c] == 3, "sound_queries": frames[0xfd] == 2,
              "control_updates": frames[0xe2] >= 2}
    start = dm.get("start") or []
    result["client_metadata"] = start[:3] == ["seeker", 516, 1689 if receipt["desktop"] else 1667]
    result["idle_advanced"] = len(start) > 3 and isinstance(start[3], (float, int)) and (dm.get("idle") or 0) > start[3]
    result["startup_settings"] = start[4:] == [1, 0, receipt["expected_preload"]]
    result["preload_reads"] = [dm.get("preload-url"), dm.get("preload-zero")] == ["http://127.0.0.1:29639/fixture.zip", 0]
    if receipt["desktop"]:
        offer = receipt.get("offer")
        if offer:
            basename = {"ftp-text-name": "path-name.txt", "ftp-file-name": "file-name.txt"}.get(offer, "feature-note.txt")
            observed = receipt["withheld_frames"] if offer == "run-file" else receipt["frames"]
            result["isolated_stock_offer"] = offer in dm and [0x9f, 38 + len(basename)] in observed
        result["playing_sound"] = any(s[:3] == [7, 1, 1] and s[3] > 0 for s in dm.get("channels") or [])
    else:
        result["idle_reset"] = dm.get("input") in (0, 1)
        stages = {s["marker"]: s for s in snapshots}
        delivered = [json.loads(label.removeprefix("VALUES ")) for label in stages if label.startswith("VALUES ")]
        result["client_received_dm_values"] = delivered == [receipt["values"]]
        events = [e for s in snapshots for e in s.get("client_events", [])]
        result["decoded"] = bool(stages) and all(not s["decode_errors"] for s in snapshots)
        for label, mode in (("flick-state", 0), ("flick-file", 1), ("flick-icon", 1)):
            stage = stages.get(label, {})
            pair = [e for e in stage.get("client_events", []) if "target" in e]
            badge = next(iter(stage.get("screen", [])), {})
            appearance = (stage.get("appearances", {}).get(str(badge.get("appearance"))) or {})
            result[label] = (len(pair) == 2 and pair[1].get("flick") == mode
                             and pair[1]["icon"] != 0xffff and pair[1]["target"] == badge.get("ref")
                             and pair[0]["target"] == pair[1]["target"] and pair[0]["key"] == pair[1]["key"]
                             and (pair[1]["icon"] != appearance.get("icon") if mode else
                                  (pair[1]["icon"], pair[1]["state"]) == (appearance.get("icon"), "right_leg")))
        for stage_name, reference in (("cursor-file", True), ("cursor-clear", False)):
            stage = stages.get(stage_name, {})
            looks = stage.get("appearances", {})
            parent = looks.get(str(stage.get("client_appearance"))) or {}
            slots = parent.get("pointers") or [{}]
            cursor = looks.get(str(slots[0].get("appearance"))) or {}
            result[stage_name] = cursor.get("icon", 0xffff) != 0xffff if reference else slots[0].get("number") == 0
        for stage_name, numeric in (("atom-pointers", False), ("atom-numeric", True)):
            stage = stages.get(stage_name, {})
            looks = stage.get("appearances", {})
            badge = next(iter(stage.get("screen", [])), {})
            slots = (looks.get(str(badge.get("appearance"))) or {}).get("pointers", [])
            result[stage_name] = len(slots) == 3 and (
                [p.get("number") for p in slots[:2]] == [7, 1] if numeric else
                all((looks.get(str(p.get("appearance"))) or {}).get("icon", 0xffff) != 0xffff for p in slots[:2]))
        result["control_values_on_wire"] = [e["control_freak"] for e in events if "control_freak" in e][-3:] == [6, 0, 1]
        for marker, value in (("panel-on", 1), ("panel-off", 0)):
            updates = [s for s in stages.get(marker, {}).get("mouse_settings", []) if "switches" in s]
            result[marker] = len(updates) == 1 and updates[0]["switches"][5] == value
        offers = [(e["offer"], e["action"]) for e in events if "offer" in e]
        expected = [(n, "##action=ftp") for n in ("feature-note.txt", "path-name.txt", "feature-note.txt", "file-name.txt")]
        expected.append(("feature-note.txt", "##action=run"))
        result["offered_names_actions"] = offers == expected
        packets = [e for e in events if "file_packet" in e]
        fixture_crcs = {zlib.crc32(b"fixture transfer" + e) for e in (b"\n", b"\r\n")}
        result["offered_bytes_received"] = len(packets) == len(expected) and all(
            e["file_packet"] == 1 and e["offset"] == 0 and e["crc32"] in fixture_crcs for e in packets)
    return result


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("dmb", "work", "out"):
        p.add_argument("--" + name, type=Path, required=True)
    p.add_argument("--server", type=Path)
    p.add_argument("--headless", type=Path)
    p.add_argument("--port", required=True, type=int)
    p.add_argument("--preload", type=int, choices=(0, 1), default=0)
    p.add_argument("--offer", choices=("ftp-text", "ftp-text-name", "ftp-file", "ftp-file-name", "run-file"))
    sys.exit(run(p.parse_args()))
