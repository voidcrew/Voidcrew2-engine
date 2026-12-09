"""Audit link traces: was every view size announced before a map was sent for it?

    python -I tools/scripts/link_trace_audit.py <folder> [<folder> ...]

A folder is what RUSTYOND_LINK_TRACE wrote (link-*.log, one file per connection), or a run
folder that holds it as `linktrace/`. Per folder it prints

  links      connections traced
  bounds     0x003e messages queued, all links
  lost       view syncs on a link that already has the world which sent a map for a view other
             than the one its last 0x003e announced, without announcing it. The client cannot
             read those grids. Must be 0.
  restored   0x003e sent by a view sync whose sent view had been forgotten (a mob bind, a self
             reference change or a replacement snapshot in the same sync as a size change)
  stale      0x003e sent by a view sync whose sent view already had the wanted size, because the
             announced size differed: an earlier size change reached the client's grids
             without an announcement
  ordinary   0x003e sent by a view sync whose sent view had another size
  redundant  0x003e whose view words equal the previous 0x003e on that link: an announcement
             the client did not need. Must be 0 (stock sends none; the client comparison
             counts them).

The rest of `bounds` are the two 0x003e of each login (world header and world burst) and any
sent outside a view sync (a world resize). Exit code 1 when a folder has a lost or a redundant
announcement.
"""
import re
import sys
from pathlib import Path

BOUNDS = re.compile(r"queued bounds world=\S+ window=(\S+) view=(\S+) inner=(\d+)x(\d+) margin=(\S+)")
RESYNC = re.compile(r"resync want=(\d+)x(\d+)\+([\d,]+)@\S+ sent=(\S+)(?: told=(\S+))? bounds_changed=(\d) refreshed=(\d)")
SIZE = re.compile(r"(\d+)x(\d+)\+([\d,]+)@")


def audit(logs):
    counts = dict.fromkeys(("bounds", "lost", "restored", "stale", "ordinary", "redundant"), 0)
    per_link = {}
    for log in logs:
        told = None          # (view_w, view_h, margins) of the last second-form 0x003e
        last_words = None    # the last 0x003e's view words as text
        pending = None       # what the next 0x003e of this view sync is
        n = 0
        for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
            m = BOUNDS.search(line)
            if m:
                n += 1
                words = m.group(0).split("window=")[1]
                if words == last_words:
                    counts["redundant"] += 1
                last_words = words
                if m[5] != "1,1,1,1":
                    told = (int(m[3]) + 2, int(m[4]) + 2, m[5])
                if pending:
                    counts[pending] += 1
                pending = None
                continue
            m = RESYNC.search(line)
            if m:
                want = (int(m[1]), int(m[2]), m[3])
                forgot = m[4] == "none"
                refreshed = m[7] == "1"
                pending = None
                if m[6] == "1" and refreshed:
                    had = SIZE.match(m[4])
                    same = had is not None and (int(had[1]), int(had[2]), had[3]) == want
                    pending = "restored" if forgot else "stale" if same else "ordinary"
                elif refreshed and told is not None and want != told:
                    counts["lost"] += 1
                    told = want      # the client is sent grids of this size from here on
                continue
            if " views " in line:
                pending = None
        counts["bounds"] += n
        per_link[n] = per_link.get(n, 0) + 1
    return counts, per_link


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    failed = False
    print(f"{'folder':24} {'links':>5} {'bounds':>6} {'lost':>5} {'restored':>8} {'stale':>5} {'ordinary':>8} "
          f"{'redundant':>9}   0x003e per link")
    for arg in sys.argv[1:]:
        folder = Path(arg)
        traces = folder / "linktrace" if (folder / "linktrace").is_dir() else folder
        logs = sorted(traces.glob("*.log"))
        counts, per_link = audit(logs)
        failed |= bool(counts["lost"] or counts["redundant"])
        shape = ", ".join(f"{k} on {v} link{'s' if v != 1 else ''}" for k, v in sorted(per_link.items()))
        print(f"{folder.name:24} {len(logs):>5} {counts['bounds']:>6} {counts['lost']:>5} {counts['restored']:>8} "
              f"{counts['stale']:>5} {counts['ordinary']:>8} {counts['redundant']:>9}   {shape}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
