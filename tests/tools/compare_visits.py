#!/usr/bin/env python3
"""Compare what two visits of one headless player were sent, category by category.

The load client writes the file (`byond-dmb load-client ... --sequence FILE`, with `reconnect`
or `replace` in its script): one row per frame, numbered per visit. A visit is one connection.

    python tests/tools/compare_visits.py FILE                      # visit 1 against visit 2
    python tests/tools/compare_visits.py FILE --first 1 --other 3 --seconds 20 --json out.json

A message's identity is its type plus its key (the control a winset names, the window a page
opens in, an asset's file name), or the type alone when it has no key. For each category the
report gives the counts, whether the identities come in the same order, and what only one
visit got. `--bodies` also requires equal body checksums, which holds only when the world is
in the same state for both visits.

Exit code 0: every category matches. 1: at least one differs. 2: the file lacks a visit.
"""

import argparse
import json
import sys
from collections import Counter
from pathlib import Path

# The order a player would notice things in; "link" and "other" restore nothing visible.
CATEGORIES = ("timing", "world settings", "resources", "interface", "browser", "verbs", "eye", "map",
              "appearance", "hud", "stat", "output", "sound", "prompt", "link", "other")


def load(path):
    visits = {}
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        visit = visits.setdefault(row["visit"], {"frames": [], "events": []})
        (visit["events"] if "event" in row else visit["frames"]).append(row)
    return visits


def received(visit, seconds):
    rows = [r for r in visit["frames"] if r["dir"] == "s2c"]
    if seconds is not None:
        rows = [r for r in rows if r["ms"] <= seconds * 1000]
    return rows


def identity(row, bodies):
    key = row.get("key")
    if bodies:
        return (row["type"], key, row.get("crc32"))
    return (row["type"], key)


def show(ident):
    return ident[0] if ident[1] is None else f"{ident[0]} {ident[1]}"


def runs(rows):
    """The categories in arrival order, each run of one category once."""
    out = []
    for row in rows:
        if not out or out[-1][0] != row["category"]:
            out.append([row["category"], 0])
        out[-1][1] += 1
    return out


def compare(first, other, bodies, ignore):
    report = {}
    names = [c for c in CATEGORIES if c not in ignore]
    for extra in sorted({r["category"] for r in first + other} - set(CATEGORIES) - set(ignore)):
        names.append(extra)
    for name in names:
        a = [identity(r, bodies) for r in first if r["category"] == name]
        b = [identity(r, bodies) for r in other if r["category"] == name]
        if not a and not b:
            continue
        ca, cb = Counter(a), Counter(b)
        only_first = sorted((show(i), n) for i, n in (ca - cb).items())
        only_other = sorted((show(i), n) for i, n in (cb - ca).items())
        if a == b:
            verdict = "same"
        elif ca == cb:
            verdict = "same messages, order differs"
        else:
            verdict = "differs"
        entry = {"first": len(a), "other": len(b), "verdict": verdict,
                 "only_first": only_first, "only_other": only_other}
        if verdict == "same messages, order differs":
            at = next(i for i, (x, y) in enumerate(zip(a, b)) if x != y)
            entry["first_difference"] = {"index": at, "first": show(a[at]), "other": show(b[at])}
        if not bodies:
            # How many of the matched messages also carry the same bytes.
            sa = Counter((r["type"], r.get("key"), r.get("crc32")) for r in first if r["category"] == name)
            sb = Counter((r["type"], r.get("key"), r.get("crc32")) for r in other if r["category"] == name)
            entry["identical_bodies"] = sum((sa & sb).values())
        report[name] = entry
    return report


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("file", type=Path)
    ap.add_argument("--first", type=int, default=1, help="the reference visit (default 1)")
    ap.add_argument("--other", type=int, default=2, help="the visit compared with it (default 2)")
    ap.add_argument("--seconds", type=float, help="compare only this long after each visit's connect")
    ap.add_argument("--bodies", action="store_true", help="identities include the body checksum")
    ap.add_argument("--ignore", action="append", default=[], metavar="CATEGORY",
                    help="leave a category out of the verdict (repeatable)")
    ap.add_argument("--limit", type=int, default=12, help="differences listed per category and side")
    ap.add_argument("--json", type=Path, help="write the full report here")
    args = ap.parse_args()

    visits = load(args.file)
    for number in (args.first, args.other):
        if number not in visits:
            print(f"visit {number} is not in {args.file} (it has {sorted(visits)})")
            return 2
    first = received(visits[args.first], args.seconds)
    other = received(visits[args.other], args.seconds)
    report = compare(first, other, args.bodies, set(args.ignore))
    differing = [name for name, entry in report.items() if entry["verdict"] != "same"]

    window = "whole visit" if args.seconds is None else f"first {args.seconds:g} s"
    print(f"visit {args.first} ({len(first)} frames) against visit {args.other} ({len(other)} frames), {window}")
    for number in (args.first, args.other):
        for event in visits[number]["events"]:
            if event["event"] == "end":
                print(f"  visit {number} ended: {event['detail']}")
    print(f"{'category':<16}{'first':>7}{'other':>7}  {'same bytes':>10}  verdict")
    for name, entry in report.items():
        same = entry.get("identical_bodies", "")
        print(f"{name:<16}{entry['first']:>7}{entry['other']:>7}  {same!s:>10}  {entry['verdict']}")
        for side, label in (("only_first", f"only visit {args.first}"), ("only_other", f"only visit {args.other}")):
            rows = entry[side]
            for text, count in rows[:args.limit]:
                print(f"      {label}: {count} x {text[:150]}")
            if len(rows) > args.limit:
                print(f"      {label}: ... and {len(rows) - args.limit} more kinds")
        if "first_difference" in entry:
            d = entry["first_difference"]
            print(f"      order first differs at message {d['index'] + 1}: {d['first'][:70]} / {d['other'][:70]}")
    order_first, order_other = runs(first), runs(other)
    same_order = [c for c, _ in order_first] == [c for c, _ in order_other]
    print(f"category order: {'same' if same_order else 'differs'}")
    if not same_order:
        for number, order in ((args.first, order_first), (args.other, order_other)):
            print(f"  visit {number}: " + " > ".join(f"{c} {n}" for c, n in order[:40]))
    print("RESULT: " + ("every category matches" if not differing else "differs in " + ", ".join(differing)))

    if args.json:
        args.json.write_text(json.dumps({
            "file": str(args.file), "first": args.first, "other": args.other, "seconds": args.seconds,
            "bodies": args.bodies, "frames": {"first": len(first), "other": len(other)},
            "categories": report, "category_runs": {"first": order_first, "other": order_other},
            "differing": differing}, indent=1), encoding="utf-8")
    return 1 if differing else 0


if __name__ == "__main__":
    sys.exit(main())
