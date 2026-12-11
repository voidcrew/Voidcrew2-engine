#!/usr/bin/env python3
"""Which appearance bodies does a server send again after a client reports appearances dropped?

    python tests/probes_net/check_dropped_members.py --client <byond-dmb exe> [--ours <byond-dmb exe>]
                                                     [--port 26171] [--keep <folder>] [--only-ours]

Plays tests/probes_net/dropped_members on dd.exe (and on `--ours`) with the engine's scripted client
(`byond-dmb load-client`, no DreamSeeker, no window). The world has four marked turfs, each with a turf
appearance that lists one overlay. The client:

  1. logs in and learns the ids (a first visit, nothing reported);
  2. in a second visit to a fresh server first jumps 58 tiles away and back with nothing reported (does a
     server forget what it sent when the whole map is replaced?), then reports with one 0x0073:
       b: the overlay only          c: the turf appearance only          d: both
     (a: nothing), stands a second, reports b's overlay a second time, walks 30 tiles away so the turfs leave its
     map, and walks back;
  3. then does what a real client does where it goes on drawing a turf without an overlay: it reports c's turf
     appearance dropped, jumps away and back, and at once reports c's overlay twice. A real client does this
     when it had dropped the overlay just before it read the turf appearance: it builds the turf appearance
     without the overlay and lists the overlay, sometimes twice.

It prints, for each server, the appearance bodies of the marked turfs that arrived in each phase, in order.
dd.exe is the oracle: nothing here is recorded in the repository. `--ours` is played twice and the script exits 1
unless both hold:

  * with RUSTYOND_DEBUG_MISSED_LOOKS=stock it sends again exactly what dd.exe sends again, each overlay before the
    turf appearance that lists it. The phase is not compared after the first report: dd.exe's own timing decides
    whether a body goes out on the way out or on the way back, and it differs from run to run;
  * by default it keeps whole what the client's map shows, which dd.exe never does. After each report it sends
    again, while the client stands still, every marked turf appearance on its map that it now counts as not
    held whole, after the overlay it lists if that is not held (`MapLink::repair_screen`): after the first
    report b's overlay and turf appearance, c's turf appearance, d's overlay and turf appearance; after the
    report of c's turf appearance in step 3 that appearance; after the reports of c's overlay that overlay and
    c's turf appearance. A turf appearance answered once is not answered again before the map is next sent for
    another reason, so the second report of b's overlay sends nothing; b's overlay and turf appearance go out
    when the walk back names b's turf again (`MapLink::ensure_turf_look`). Nothing else is sent again: what
    dd.exe sends again on the walk back and after the jump back, the client already has.
"""
import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(REPO / "tools" / "scripts"))
sys.path.insert(0, str(REPO / "tools" / "vc"))
import winproc  # noqa: E402
from clientdiff import wire  # noqa: E402

WORLD = HERE / "dropped_members"
KINDS = "abcd"
STEPS = 30
S2C_APPEARANCE = "0x0026"


def byond_bin():
    return Path(os.environ.get("BYOND_BIN") or r"C:\Program Files (x86)\BYOND\bin")


def compile_world():
    dme, dmb = WORLD / "dropped_members.dme", WORLD / "dropped_members.dmb"
    if dmb.exists() and dmb.stat().st_mtime >= dme.stat().st_mtime:
        return dmb
    done = winproc.run([str(byond_bin() / "dm.exe"), dme.name], cwd=WORLD, capture_output=True, text=True)
    if done.returncode != 0 or not dmb.exists():
        sys.exit(f"dm.exe failed:\n{done.stdout}\n{done.stderr}")
    return dmb


def serve(action, port, engine=None, dmb=None, exe=None, switches=None):
    cmd = [sys.executable, "-I", str(REPO / "tools" / "scripts" / "serve.py"), action, "--port", str(port)]
    if action == "start":
        cmd += ["--engine", engine, "--dmb", str(dmb), "--max-sec", "120"]
        if exe:
            cmd += ["--exe", str(exe)]
    # The server inherits the environment of serve.py.
    done = winproc.run(cmd, capture_output=True, text=True, env={**os.environ, **(switches or {})})
    if action == "start" and done.returncode != 0:
        sys.exit(f"server did not start: {done.stdout}{done.stderr}")


def play(client, port, script, out, seconds):
    """One visit of the scripted client; returns the rows of its record."""
    script_path, record = out.with_suffix(".script.txt"), out.with_suffix(".jsonl")
    script_path.write_text("\n".join(script) + "\n", encoding="utf-8")
    record.unlink(missing_ok=True)
    cmd = [str(client), "load-client", "--connect", f"127.0.0.1:{port}", "--clients", "1", "--script", str(script_path),
           "--sequence", str(record), "--bodies", "--duration", str(seconds)]
    done = winproc.run(cmd, capture_output=True, text=True, timeout=seconds + 60)
    if not record.exists():
        sys.exit(f"the client left no record (exit {done.returncode}):\n{done.stdout[-2000:]}\n{done.stderr[-2000:]}")
    return [json.loads(line) for line in record.read_text(encoding="utf-8").splitlines() if line.strip()]


def bodies(rows):
    """(mark the row came after, decoded appearance) for every 0x0026 received."""
    mark = "login"
    for row in rows:
        if row.get("event") == "mark":
            mark = row.get("detail", "")
        elif row.get("dir") == "s2c" and row.get("type") == S2C_APPEARANCE and row.get("hex"):
            yield mark, wire.appearance(bytes.fromhex(row["hex"]))


def learn(rows):
    """The ids of each kind's turf appearance and overlay, from the bodies a visit received."""
    looks = {a["id"]: a for _, a in bodies(rows)}
    ids = {}
    for look in looks.values():
        if look["name"].startswith("turf ") and look["name"][5:] in KINDS and len(look["overlays"]) == 1:
            member = looks.get(look["overlays"][0])
            if member is None or member["icon_state"] != f"member {look['name'][5:]}":
                sys.exit(f"{look['name']} lists {look['overlays']}, which is not its overlay")
            ids[look["name"][5:]] = (look["id"], member["id"])
    if sorted(ids) != list(KINDS):
        names = sorted({a["name"] for a in looks.values()})
        sys.exit(f"the visit did not receive the four marked turfs (got kinds {sorted(ids)}; names {names})")
    return ids


def le32(*ids):
    return "".join(int(i).to_bytes(4, "little").hex() for i in ids)


def second_script(ids):
    dropped = le32(ids["b"][1], ids["c"][0], ids["d"][0], ids["d"][1])
    lines = ["idle 2", "mark arrived", "topic ?jump=70", "idle 1.5", "mark jumped", "topic ?jump=12", "idle 1.5",
             "mark reported", f"raw 0073 {dropped}", "idle 1", "mark again", f"raw 0073 {le32(ids['b'][1])}", "idle 1",
             "mark away"]
    for direction, mark in (("east", "back"), ("west", "done")):
        for _ in range(STEPS):
            lines += [f"walk {direction}", "idle 0.1"]
        lines += ["idle 1", f"mark {mark}"]
    # Step 3.
    turf_c, member_c = le32(ids["c"][0]), le32(ids["c"][1])
    lines += [f"raw 0073 {turf_c}", "idle 0.5", "topic ?jump=70", "idle 1.5", "mark rebuilt", "topic ?jump=12", "idle 0.7",
              "mark missed", f"raw 0073 {member_c}", f"raw 0073 {member_c}", "idle 1.5", "mark end"]
    return lines + ["idle 0.5", "stop"]


def probe(label, engine, client, port, dmb, exe, keep, switches=None):
    serve("start", port, engine, dmb, exe, switches)
    try:
        first = learn(play(client, port, ["idle 2", "mark arrived", "idle 1", "stop"], keep / f"{label}-first", 6))
    finally:
        serve("stop", port)
    time.sleep(0.5)
    serve("start", port, engine, dmb, exe, switches)
    try:
        # A scripted step takes about a third of a second.
        rows = play(client, port, second_script(first), keep / f"{label}-second", 2 * STEPS * 0.4 + 26)
    finally:
        serve("stop", port)
    again = learn(rows)
    if again != first:
        sys.exit(f"{label}: the ids differ between the two visits ({first} then {again}); the report named the wrong ones")
    names = {}
    for kind, (turf, member) in first.items():
        names[turf], names[member] = f"turf {kind}", f"member {kind}"
    marks = [row.get("detail") for row in rows if row.get("event") == "mark"]
    if "back" not in marks or "end" not in marks:
        sys.exit(f"{label}: the script did not finish (marks {marks})")
    # What came while walking back, after the row of marked turfs had left the client's map.
    by_mark = {}
    for mark, a in bodies(rows):
        if a["id"] in names:
            by_mark.setdefault(mark, []).append(names[a["id"]])
    return {mark: by_mark.get(mark, []) for mark in BEFORE + AFTER}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--client", required=True, type=Path, help="a byond-dmb exe, for its load client")
    parser.add_argument("--ours", type=Path, help="a byond-dmb exe to serve the same world and compare with dd.exe")
    parser.add_argument("--only-ours", action="store_true", help="skip dd.exe; print what --ours sends")
    parser.add_argument("--port", type=int, default=26171)
    parser.add_argument("--keep", type=Path, help="folder for the client's records (default: a temporary one)")
    args = parser.parse_args()
    keep = args.keep or Path(tempfile.mkdtemp(prefix="rustyond-dropped-members-"))
    keep.mkdir(parents=True, exist_ok=True)
    dmb = compile_world()
    results = {}
    if not args.only_ours:
        results["dd.exe"] = probe("dd", "dd", args.client, args.port, dmb, None, keep)
    if args.ours:
        results[OURS_STOCK] = probe("ours-stock", "ours", args.client, args.port + 1, dmb, args.ours, keep,
                                    {"RUSTYOND_DEBUG_MISSED_LOOKS": "stock"})
        results[OURS] = probe("ours", "ours", args.client, args.port + 2, dmb, args.ours, keep,
                              {"RUSTYOND_DEBUG_MISSED_LOOKS": ""})
    print("reported dropped: member b; turf c; turf d and member d. Nothing of a. Later turf c again, then member c twice.")
    told = {"arrived": "while jumping away (nothing reported yet)", "jumped": "after jumping back (nothing reported yet)",
            "reported": "after the report, standing still", "again": "after member b is reported a second time, standing still",
            "away": "while walking away", "back": "while walking back", "done": "after turf c is reported again, jumping away",
            "rebuilt": "after jumping back", "missed": "after member c is reported twice, standing still"}
    for label, sent in results.items():
        for mark, what in told.items():
            print(f"{label}: sent again {what}: {', '.join(sent[mark]) or 'nothing'}")
    print(f"records in {keep}")
    if args.only_ours or not args.ours:
        return 0
    failures = []
    problem = resend_problem(results["dd.exe"], results[OURS_STOCK])
    if problem:
        failures.append(f"with RUSTYOND_DEBUG_MISSED_LOOKS=stock {problem}")
    problem = repair_problem(results["dd.exe"], results[OURS])
    if problem:
        failures.append(problem)
    for failure in failures:
        print(f"FAIL: {failure}")
    if not failures:
        print("PASS: under DD's rule the engine sends again what dd.exe sends again; by default it sends again, right "
              "after each report, what the client's map shows of the reported appearances, each overlay before the "
              "turf appearance that lists it, and member b and then turf b when the walk names turf b again")
    return 1 if failures else 0


OURS_STOCK = "ours, DD's rule"
OURS = "ours"
BEFORE = ("arrived", "jumped")
AFTER = ("reported", "again", "away", "back", "done", "rebuilt", "missed")
# What the engine sends again by default, phase by phase (the walk away and back counts as one phase).
DEFAULT = {
    "reported": ["member b", "turf b", "turf c", "member d", "turf d"],
    "again": [],
    "walk": ["member b", "turf b"],
    "done": ["turf c"],
    "rebuilt": [],
    "missed": ["member c", "turf c"],
}


def after_report(sent):
    return [name for mark in AFTER for name in sent[mark]]


def resend_problem(stock, ours):
    """Why `ours` did not send again what `stock` did; or None. Before the report the phases must agree; after
    it only what was sent, and that an overlay came before the turf appearance listing it."""
    for mark in BEFORE:
        if ours[mark] != stock[mark]:
            return f"the engine sent {ours[mark] or 'nothing'} where dd.exe sent {stock[mark] or 'nothing'} (phase {mark})"
    ours_after, stock_after = after_report(ours), after_report(stock)
    if sorted(ours_after) != sorted(stock_after):
        return f"after the report the engine sent {ours_after or 'nothing'} where dd.exe sent {stock_after or 'nothing'}"
    for sent, who in ((ours_after, "the engine"), (stock_after, "dd.exe")):
        for kind in KINDS:
            member, turf = f"member {kind}", f"turf {kind}"
            if member in sent and turf in sent and sent.index(member) > sent.index(turf):
                return f"{who} sent {turf} before {member}"
    return None


def repair_problem(stock, ours):
    """Why `ours` did not send again exactly what the default rule says (`DEFAULT`); or None."""
    for mark in BEFORE:
        if ours[mark] != stock[mark]:
            return f"the engine sent {ours[mark] or 'nothing'} where dd.exe sent {stock[mark] or 'nothing'} (phase {mark})"
    sent = {**ours, "walk": ours["away"] + ours["back"]}
    for phase, want in DEFAULT.items():
        if sent[phase] != want:
            return (f"by default the engine should send again {want or 'nothing'} in phase '{phase}'; "
                    f"it sent {sent[phase] or 'nothing'}")
    return None


if __name__ == "__main__":
    sys.exit(main())
