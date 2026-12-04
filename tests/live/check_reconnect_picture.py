"""Compare a stationary player's cold picture against DM across a link replacement.
Compile reconnect_picture.dme first, then run this under the small-world gate.
"""
import argparse
import hashlib
import json
import os
import shutil
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/scripts"))
import winproc


def picture(row, role):
    defs = row["appearances"]
    def appearance(obj):
        return defs.get(str(obj["appearance"])) or {}
    def name(obj):
        return appearance(obj).get("name", "")
    cells = [c for c in row["cells"] if c["in_bounds"]]
    hud = [appearance(obj) for obj in row["screen"]]
    objects = [obj for cell in cells for obj in cell["movables"]]
    proper = {"body": "station body", "ghost": "station ghost", "lobby": "lobby viewer"}[role]
    return dict(marker=row["marker"], eye=row["eye"], view=row["view"], explicit_eye=row["explicit_eye"],
                visible=len(cells), deck=sum(name(c).endswith("lit deck") for c in cells),
                deck_icons=sorted({appearance(c)["icon"] for c in cells if name(c).endswith("lit deck")}),
                player=any(name(o).endswith(proper) for o in objects),
                lamp=any(name(o).endswith("deck light") and appearance(o).get("icon", 65535) != 65535 for o in objects),
                master=any(h.get("plane") == 0 and h.get("render_target") == "*deck" for h in hud),
                relay=any(h.get("plane") == 1 and h.get("render_source") == "*deck" for h in hud),
                badge=any(h.get("name", "").endswith("station badge") and h.get("plane") == 2 for h in hud),
                unresolved=sum(v is None for v in defs.values()), errors=row["decode_errors"])


def run(a):
    work = a.work.resolve()
    work.mkdir(parents=True)
    for suffix in (".dmb", ".rsc", ".dmf"):
        shutil.copyfile(a.dmb.with_suffix(suffix), work / ("reconnect_picture" + suffix))
    if a.mode == "reboot":
        (work / "reboot.txt").touch()
    if a.role != "body":
        (work / (a.role + ".txt")).touch()
    env = dict(os.environ, TMP=str(work), TEMP=str(work), TMPDIR=str(work), RUSTYOND_TILES="all")
    ctl = [sys.executable, "-IB", str(ROOT / "tools/scripts/serve.py")]
    launched = []
    runs = []
    receipt = {"mode": a.mode, "role": a.role, "server": a.server.name, "hashes": {
        p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in (a.server, a.client, a.dmb)}}

    def observer(i, script, duration):
        script_file = work / f"idle-{i}.txt"
        script_file.write_text(script + "\nidle 90\n")
        log = work / f"observer-{i}.log"
        pictures = work / f"pictures-{i}.ndjson"
        with log.open("wb") as f:
            p = winproc.popen([str(a.client), "load-client", "--connect", f"127.0.0.1:{a.port}",
                "--clients", "1", "--duration", str(duration), "--script", str(script_file),
                "--picture", str(pictures)], env=env, stdout=f, stderr=f)
        launched.append(p)
        runs.append((p, log, pictures))
        return p

    try:
        args = ["--engine", "dd"] if a.stock else ["--engine", "ours", "--exe", str(a.server)]
        limits = [] if a.stock else ["--", "--boot-max-rss-mib", "512", "--boot-wall-limit", "65"]
        winproc.run([*ctl, "start", *args, "--dmb", str(work / a.dmb.name), "--bind-address", "127.0.0.1",
            "--port", str(a.port), "--max-sec", "65", "--wait-sec", "12", *limits], env=env, check=True)
        if a.mode == "reboot":
            observer(1, "idle 50", 28).wait(timeout=35)
        else:
            first = observer(1, "wait-picture early-1\nquit" if a.mode == "quit" else "idle 60",
                             5 if a.mode != "overlap" else 35)
            if a.mode == "overlap":
                until = time.monotonic() + 12
                while not (runs[0][2].exists() and runs[0][2].stat().st_size):
                    if first.poll() is not None or time.monotonic() > until:
                        raise RuntimeError("first picture not ready at replacement")
                    time.sleep(.05)
            else:
                first.wait(timeout=10)
            observer(2, "wait-picture still-2\nwalk east" if a.role == "body" else "idle 60", 17).wait(timeout=24)
    finally:
        for proc in launched:
            if proc.poll() is None:
                proc.kill()
            proc.wait(5)
        if (work / "rustyond-serve" / f"{a.port}.json").exists():
            winproc.run([*ctl, "stop", "--port", str(a.port)], env=env, check=True)
        receipt["observers"] = []
        snapshots = {}
        for proc, log, pics in runs:
            frames = [json.loads(s) for s in log.read_bytes().splitlines() if s.startswith(b"{")]
            summary = next((r for r in frames if r["event"] == "summary"), {})
            rows = [picture(json.loads(s), a.role) for s in pics.read_bytes().splitlines()] if pics.exists() else []
            snapshots.update((r["marker"], r) for r in rows)
            receipt["observers"].append(dict(exit=proc.returncode, disconnects=[r["reason"] for r in frames if r["event"] == "disconnect"],
                rx={k:v["messages"] for k,v in summary.get("rx_by_kind", {}).items()}, snapshots=rows))
        path = work / "events.txt"
        events = path.read_text().splitlines() if path.exists() else []
        receipt["dm"] = events
        def correct(marker, x):
            r = snapshots.get(marker, {})
            return (r.get("eye") == [x, 16, 2] and r["view"] == [5, 5]
                    and r["explicit_eye"] == (a.role == "lobby")
                    and r["player"] == (a.role != "lobby")
                    and r["deck"] == 25 and r["deck_icons"] == [1]
                    and all(r[k] for k in ("master", "relay", "badge", "lamp"))
                    and not r["unresolved"] and not r["errors"])
        x = 17 if a.role == "lobby" else 16
        n = 1 if a.mode == "reboot" else 2
        checks = {"first_picture": correct("early-1", x), "return_early": correct("early-2", x),
                  "return_still": correct("still-2", x), "stationary_dm": f"still-2 16 16 2 {n} 0 3" in events,
                  "returned_mob": f"join 2 {n} 16 16 2" in events}
        if a.mode == "quit":
            checks["quit_ack"] = "server quit (reason Some(0))" in receipt["observers"][0]["disconnects"]
        if a.mode != "reboot" and a.role == "body":
            checks["moved"] = correct("moved-2", 17)
        receipt["checks"] = checks
        a.out.write_text(json.dumps(receipt, indent=2) + "\n")
        print(checks, flush=True)
    return int(not all(checks.values()))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    for opt in ("server", "client", "dmb", "work", "out"):
        p.add_argument("--" + opt, type=Path, required=True)
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--mode", choices=("quit","close","overlap","reboot"), required=True)
    p.add_argument("--role", choices=("body","lobby","ghost"), default="body")
    p.add_argument("--stock", action="store_true")
    sys.exit(run(p.parse_args()))
