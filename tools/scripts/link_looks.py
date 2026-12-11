"""Read the appearance lines of a RUSTYOND_LINK_TRACE file (see docs/DEBUGGING.md).

  python tools/scripts/link_looks.py <link-*.log or folder> summary
  python tools/scripts/link_looks.py <link-*.log or folder> faults [--limit N]
  python tools/scripts/link_looks.py <link-*.log or folder> cell X,Y,Z [X,Y,Z ...]
  python tools/scripts/link_looks.py <link-*.log or folder> rect X0,Y0,X1,Y1,Z [--members]
  python tools/scripts/link_looks.py <link-*.log or folder> id N [N ...]
  python tools/scripts/link_looks.py <link-*.log or folder> reports [--limit N]
  python tools/scripts/link_looks.py <link-*.log or folder> repairs [--limit N]

`summary` counts what the client dropped and asked for, the namings of map cells and the faults found
(an appearance named to the client that it dropped, was never sent, or holds with another body).
`cell` and `rect` need a trace made with RUSTYOND_LINK_TRACE_LOOKS=1: they print, for each naming of a
cell, the turf appearance named and its members exactly as the client had been sent them at that moment
(icon, state hash, layer, plane, pixel offset). Coordinates are the ones the trace prints for cells (`named=x,y,z:id`).
`id` prints the life of appearances on the link in time order: each body sent, each report from the client
that it dropped them (needs the per-id lists of RUSTYOND_LINK_TRACE_LOOKS=1), each request, and each map
naming that uses them, as a turf appearance or as a member of one (with the number of cells).
`reports` (same need) goes through the client's reports of dropped appearances and counts the ids it reported
while it kept, unreported, an appearance whose body lists them as an overlay or underlay: named again, such an
appearance is drawn without them unless they are sent again. Reports less than 0.1 s apart count as one.
`repairs` lists what followed the client's reports where the map on its screen needed something it then lacked:
`looks_repaired` (the cells of its map cache whose turf appearance it was counted as not holding whole: what was
missing was sent, then the turf appearance, and the cells were named again) or, with the repair switched off by
RUSTYOND_DEBUG_MISSED_LOOKS=stock, `looks_unrepaired` (the same cells, left as DD leaves them). With
RUSTYOND_DEBUG_MISSED_LOOKS_DELAY_MS an answer shows twice: `looks_repair_held` when the report arrives and
`looks_repaired` when the answer is sent. `summary` also counts `looks_again`: map frames before which turf
appearances the client held were sent again whole, because it had dropped something they list.
Times are printed as seconds within the current thousand (`386.715`), the same in every command.
A folder means its largest link file (the player's; the others are refused or short connections).
"""
import collections
import os
import sys


def pick(path):
    if os.path.isdir(path):
        files = [os.path.join(path, n) for n in os.listdir(path) if n.startswith("link-") and n.endswith(".log")]
        if not files:
            sys.exit(f"no link-*.log in {path}")
        return max(files, key=os.path.getsize)
    return path


def fields(words):
    out = {}
    for word in words:
        key, sep, value = word.partition("=")
        if sep:
            out[key] = value
    return out


def events(path):
    """(time in microseconds, stage, the rest of the line) for each line."""
    with open(path, encoding="utf-8", errors="replace") as lines:
        for line in lines:
            time, _, rest = line.rstrip("\n").partition(" ")
            stage, _, detail = rest.partition(" ")
            if time.isdigit():
                yield int(time), stage, detail


def named_cells(detail):
    """The cells of a `looks_named` line: (x, y, z) -> turf appearance id."""
    _, _, named = detail.partition(" named=")
    for item in named.split():
        cell, _, appearance = item.partition(":")
        if cell.startswith("#"):
            yield cell, int(appearance)
        else:
            yield tuple(int(v) for v in cell.split(",")), int(appearance)


def describe(look):
    if look is None:
        return "never sent"
    if "unread" in look:
        return f"bytes={look.get('bytes')} (unreadable)"
    return (f"icon={look.get('icon')} state={look.get('state')} layer={look.get('layer')} plane={look.get('plane')} "
            f"pixel={look.get('pixel')} dir={look.get('dir')}")


def members_of(look):
    if not look or not look.get("members"):
        return []
    return [int(v) for v in look["members"].split(",") if v]


def summary(path):
    drops, requests, namings, cells, members = [], [], 0, 0, 0
    faults = collections.Counter()
    looks_sent, grids = 0, collections.Counter()
    mended = collections.Counter()
    first = last = None
    for time, stage, detail in events(path):
        first = first if first is not None else time
        last = time
        f = fields(detail.split())
        if stage == "appearance_dropped":
            drops.append((int(f["ids"]), int(f.get("ignored", 0))))
        elif stage == "appearance_request":
            requests.append(int(f["ids"]))
        elif stage == "looks_named":
            namings += 1
            cells += int(f["cells"])
            members += int(f["members"])
        elif stage == "look_fault":
            faults[("member " if "member" in f else "turf ") + f["why"]] += 1
        elif stage == "look":
            looks_sent += 1
        elif stage == "looks_again":
            mended["looks_again"] += 1
            mended["looks_again turfs"] += int(f.get("turfs", 0))
        elif stage in ("looks_repaired", "looks_unrepaired", "looks_repair_held"):
            mended[stage] += 1
            mended[stage + " bodies"] += int(f.get("looks", 0))
            mended[stage + " cells"] += int(f.get("cells", 0))
            mended[stage + " bytes"] += int(f.get("bytes", 0))
        elif stage == "queued":
            kind = detail.split(" ", 1)[0]
            if kind in ("turf_grid", "turf_delta", "cell_refresh", "area_grid"):
                grids[kind] += 1
    print(path)
    if first is not None:
        print(f"  {(last - first) / 1e6:.1f} s of trace")
    print(f"  client dropped: {len(drops)} messages, {sum(d[0] for d in drops)} ids, largest {max((d[0] for d in drops), default=0)}"
          f", ids the engine ignored {sum(d[1] for d in drops)}")
    print(f"  client asked again: {len(requests)} messages, {sum(requests)} ids, largest {max(requests, default=0)}")
    print(f"  map frames: {dict(grids)}")
    print(f"  cells named: {namings} namings, {cells} cells, {members} overlay/underlay members; appearances printed {looks_sent}")
    print(f"  faults: {sum(faults.values())} {dict(faults)}")
    print(f"  repairs (turfs sent again whole before a map frame; map cells made whole again after a report): "
          f"{dict((k, v) for k, v in mended.items() if v)}")
    return sum(faults.values())


def repairs(path, limit):
    shown = 0
    for time, stage, detail in events(path):
        if stage in ("looks_repaired", "looks_unrepaired", "looks_repair_held"):
            if shown < limit:
                head, _, named = detail.partition(" named=")
                print(clock(time), stage, head)
                if named:
                    print("   ", named)
            shown += 1
    print(f"{shown} times a report left map cells naming a turf appearance the client was counted as not holding whole")


def faults(path, limit):
    shown = 0
    for time, stage, detail in events(path):
        if stage == "look_fault":
            if shown < limit:
                print(time, detail)
            shown += 1
    print(f"{shown} faults")


def history(path, wanted, with_members=True):
    """Each naming of the wanted cells, with the appearance tree as sent up to then."""
    looks = {}
    dropped = set()
    for time, stage, detail in events(path):
        if stage == "look":
            f = fields(detail.split())
            looks[int(f["id"])] = f
            dropped.discard(int(f["id"]))
        elif stage == "looks_named":
            for cell, appearance in named_cells(detail):
                if cell not in wanted:
                    continue
                look = looks.get(appearance)
                state = " DROPPED" if appearance in dropped else ""
                members = members_of(look)
                print(f"{time} cell={cell} appearance={appearance}{state} {describe(look)} members={len(members)}")
                if with_members:
                    for member in members:
                        state = " DROPPED" if member in dropped else ""
                        print(f"    {member}{state} {describe(looks.get(member))}")
        elif stage == "look_fault":
            f = fields(detail.split())
            cell = f.get("cell", "")
            key = cell if cell.startswith("#") else tuple(int(v) for v in cell.split(","))
            if key in wanted:
                print(f"{time} FAULT {detail}")


def clock(time):
    """Microseconds since the epoch as seconds within the current thousand."""
    return f"{time // 1_000_000 % 1000}.{time // 1000 % 1000:03d}"


def life(path, wanted):
    """Every event that touches the wanted appearance ids."""
    members = {}
    for time, stage, detail in events(path):
        f = fields(detail.split())
        if stage == "look":
            ident = int(f["id"])
            members[ident] = members_of(f)
            if ident in wanted:
                print(f"{clock(time)} {ident} body sent ({describe(f)}; members {f.get('members') or 'none'})")
            for member in members[ident]:
                if member in wanted:
                    print(f"{clock(time)} {member} listed by the body of {ident}")
        elif stage in ("appearance_dropped_ids", "appearance_request_ids"):
            listed = {int(v) for v in f.get("ids", "").split(",") if v}
            what = "reported dropped by the client" if stage == "appearance_dropped_ids" else "asked for by the client"
            for ident in sorted(listed & wanted):
                print(f"{clock(time)} {ident} {what} (one of {len(listed)})")
        elif stage == "appearance_dropped" and not wanted:
            print(f"{clock(time)} drop report {detail}")
        elif stage == "looks_named":
            as_turf, as_member, first = collections.Counter(), collections.Counter(), None
            for cell, appearance in named_cells(detail):
                first = first or cell
                if appearance in wanted:
                    as_turf[appearance] += 1
                for member in members.get(appearance, ()):
                    if member in wanted:
                        as_member[member] += 1
            cells = f.get("cells")
            for ident in sorted(set(as_turf) | set(as_member)):
                print(f"{clock(time)} {ident} named: turf appearance of {as_turf[ident]} cells, member under {as_member[ident]} cells"
                      f" (naming of {cells} cells from {first})")
        elif stage in ("look_fault", "look_sent_fault"):
            if int(f.get("member", -1)) in wanted or int(f.get("turf_appearance", f.get("id", -1))) in wanted:
                print(f"{clock(time)} FAULT {stage} {detail}")


def spread(values):
    if not values:
        return "none"
    values = sorted(values)
    return f"{values[0]:.1f} / {values[len(values) // 2]:.1f} / {values[-1]:.1f} s (least / median / most)"


def reports(path, limit):
    """Which reported ids were still listed by an appearance the client kept."""
    members, parents, sent_at, held = {}, collections.defaultdict(set), {}, set()
    pending, pending_at = [], 0
    messages = bursts = total = alone = 0
    kept_parents, member_ages, parent_ages = set(), [], []

    def flush():
        nonlocal pending, bursts, total, alone
        if not pending:
            return
        listed = {ident for message in pending for ident in message}
        held.difference_update(listed)
        orphans = 0
        for ident in listed:
            keepers = [parent for parent in parents.get(ident, ()) if parent in held]
            if keepers:
                orphans += 1
                member_ages.append((pending_at - sent_at.get(ident, pending_at)) / 1e6)
                parent_ages.extend((pending_at - sent_at[parent]) / 1e6 for parent in keepers)
                kept_parents.update(keepers)
        bursts += 1
        total += len(listed)
        alone += orphans
        if bursts <= limit:
            print(f"{clock(pending_at)} {len(pending)} report(s), {len(listed)} ids: {orphans} still listed by an appearance the client kept")
        pending = []

    for time, stage, detail in events(path):
        if stage == "appearance_dropped_ids":
            if pending and time - pending_at > 100_000:
                flush()
            f = fields(detail.split())
            pending.append([int(v) for v in f.get("ids", "").split(",") if v])
            pending_at = time
            messages += 1
            continue
        if pending and (stage in ("look", "looks_named") or time - pending_at > 100_000):
            flush()
        if stage == "look":
            f = fields(detail.split())
            ident = int(f["id"])
            for member in members.get(ident, ()):
                parents[member].discard(ident)
            members[ident] = members_of(f)
            for member in members[ident]:
                parents[member].add(ident)
            held.add(ident)
            sent_at[ident] = time
    flush()
    print(f"{messages} reports in {bursts} bursts, {total} ids")
    print(f"ids reported while an appearance that lists them was kept: {alone}, under {len(kept_parents)} kept appearances")
    print(f"  time since those ids were last sent: {spread(member_ages)}")
    print(f"  time since the appearances that kept listing them were last sent: {spread(parent_ages)}")


def main():
    args = sys.argv[1:]
    if len(args) < 2:
        sys.exit(__doc__)
    path, command, rest = pick(args[0]), args[1], args[2:]
    if command == "summary":
        sys.exit(1 if summary(path) else 0)
    if command == "repairs":
        limit = int(args[args.index("--limit") + 1]) if "--limit" in args else 40
        repairs(path, limit)
        return
    if command == "faults":
        limit = int(rest[rest.index("--limit") + 1]) if "--limit" in rest else 40
        faults(path, limit)
    elif command == "cell":
        history(path, {tuple(int(v) for v in item.split(",")) for item in rest})
    elif command == "id":
        life(path, {int(v) for v in rest})
    elif command == "reports":
        reports(path, int(rest[rest.index("--limit") + 1]) if "--limit" in rest else 0)
    elif command == "rect":
        x0, y0, x1, y1, z = (int(v) for v in rest[0].split(","))
        wanted = {(x, y, z) for x in range(x0, x1 + 1) for y in range(y0, y1 + 1)}
        history(path, wanted, "--members" in rest)
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
