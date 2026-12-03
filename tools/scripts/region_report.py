"""Summarize a RustDream region trace. All durations in the input are nanoseconds."""
import argparse
import csv
import math
import statistics
from collections import Counter, defaultdict
from pathlib import Path


def percentage(value, total):
    return f"{100 * value / total:.2f}%" if total else "—"


def pctl(values, q):
    return sorted(values)[max(0, math.ceil(q * len(values)) - 1)]


def read_trace(path):
    sites, markers, rects, ticks = {}, {}, [], {}
    units = defaultdict(list)
    with path.open(encoding="utf-8") as stream:
        header = stream.readline().rstrip()
        if header not in ("REGION\t1", "REGION\t2"):
            raise ValueError("expected REGION v1 or v2 trace")
        for line in stream:
            tag, *row = line.rstrip("\r\n").split("\t")
            if tag == "T":
                tick, wt, busy = row
                if int(tick) in ticks:
                    raise ValueError(f"duplicate tick {tick}")
                ticks[int(tick)] = float(wt), int(busy)
            elif tag == "U":
                tick, ss, kind, proc, z, site, ns, *faults = row
                if header == "REGION\t2":
                    if len(faults) != 7:
                        raise ValueError("invalid REGION v2 unit")
                    # This report reproduces the historical partition and first-
                    # fault statistics. level_report.py uses the extra fields.
                    faults = faults[:4]
                if len(faults) != 4:
                    raise ValueError("expected four first-fault site IDs")
                units[int(tick)].append((ss, kind, proc, int(z), int(site), int(ns), *map(int, faults)))
            elif tag == "S":
                number, *detail = row
                sites[int(number)] = detail
            elif tag == "B":
                rects.append(tuple(map(int, row)))
            elif tag == "M":
                markers[row[0]] = int(row[1]), float(row[2])
            else:
                raise ValueError(f"unknown record {tag}")
    return ticks, units, sites, markers, rects


def cell(s):
    return str(s).replace("|", r"\|").replace("\r", "").replace("\n", " ")


def table(head, rows):
    yield "| " + " | ".join(head) + " |"
    yield "| " + " | ".join(["---"] * len(head)) + " |"
    for row in rows:
        yield "| " + " | ".join(map(cell, row)) + " |"
    yield ""


def report(ticks, units, sites, fine, threads, sparse):
    subsystems = defaultdict(Counter)
    times, counts, faults, blocked, by_kind = Counter(), Counter(), Counter(), Counter(), Counter()
    distribution = defaultdict(Counter)
    upper = Counter()
    hottest = 0
    mapped_clean = mapped_snapshot = 0
    total_busy = 0
    for tick, (wt, envelope) in ticks.items():
        regions, clean, snapshot, mapped = Counter(), Counter(), Counter(), Counter()
        observed = 0
        for ss, kind, _, z, site, ns, zr, zw, sr, sw in units.get(tick, []):
            read, write = (sr, sw) if fine else (zr, zw)
            bucket = "Write fault" if write else "Read only" if read else "Clean"
            region = "No home" if not z else f"z{z}"
            if z and fine:
                region += f"/site{site}" if site > 0 else f"/area{-1-site}" if site < 0 else "/remainder"
            regions[region] += ns
            observed += ns
            times[bucket] += ns
            counts[bucket] += 1
            by_kind[kind] += ns
            ss = ss.removeprefix("/datum/controller/subsystem/") if ss != "-" else "(outside fire)"
            subsystems[ss][bucket] += ns
            for rw, site_id in [("read", read), ("write", write)]:
                if site_id:
                    faults[rw, site_id] += 1
            if write or read:
                blocked["write" if write else "read", write or read] += ns
            if z:
                mapped[region] += ns
            if z and not write:
                snapshot[region] += ns
                if not read:
                    clean[region] += ns

        mapped_clean += sum(clean.values())
        mapped_snapshot += sum(snapshot.values())
        if observed > envelope:
            raise ValueError(f"tick {tick} has {observed} ns of units in a {envelope} ns envelope")
        total = envelope
        total_busy += total
        times["Outside units"] += total - observed
        regional = [v for k, v in regions.items() if k != "No home"]
        hottest += max(regional, default=0)
        for region, ns in regions.items():
            distribution[region][tick] = ns
            if sparse:
                sparse.writerow(("site" if fine else "z", tick, wt, region, ns, total))
        if sparse:
            sparse.writerow(("site" if fine else "z", tick, wt, "Outside units", total-observed, total))
        for model, eligible in [("Strict", clean), ("Snapshot reads", snapshot), ("All mapped writes repaired", mapped)]:
            work = sum(eligible.values())
            largest = max(eligible.values(), default=0)
            for n in threads:
                upper[model, n] += total - work + max(work / n, largest)

    yield "## " + ("Site partition" if fine else "Z-level partition")
    yield ""
    yield f"Measured busy time was {total_busy / 1e9:.3f} s. {sum(counts.values()):,} awake units contributed {sum(by_kind.values()) / 1e9:.3f} s."
    yield ""
    labels = ["Clean", "Read only", "Write fault", "Outside units"]
    yield from table(["Classification", "Units", "Busy time", "Share"], [
        (k, f"{counts[k]:,}" if k != "Outside units" else "—", f"{times[k]/1e9:.3f} s", percentage(times[k], total_busy)) for k in labels
    ])
    yield f"Mapped clean units account for {percentage(mapped_clean,total_busy)} of tick work. Permitting foreign snapshot reads raises eligibility to {percentage(mapped_snapshot,total_busy)}."
    yield ""
    readers = sum(v for (k, _), v in faults.items() if k == "read")
    writers = sum(v for (k, _), v in faults.items() if k == "write")
    yield f"{readers:,} units had a foreign read, and {writers:,} had a foreign or global write. A unit may have both."
    yield ""
    yield from table(["Bound model"] + [f"{n} thread" if n == 1 else f"{n} threads" for n in threads], [
        [model] + [f"{total_busy / upper[model,n]:.4f}×" if upper[model,n] else "—" for n in threads]
        for model in ["Strict", "Snapshot reads", "All mapped writes repaired"]
    ])
    yield "The last row is a sensitivity estimate. It admits every mapped unit, even units observed writing shared state. It would require fixing or deferring every such write."
    yield ""
    yield "### Subsystems"
    yield ""
    yield from table(["Subsystem", "Busy time (ms)", "Share of tick work", "Clean", "Read only", "Write fault"], [
        [ss, f"{sum(v.values())/1e6:.2f}", percentage(sum(v.values()),total_busy)] +
        [percentage(v[k],sum(v.values())) for k in labels[:3]] for ss,v in sorted(subsystems.items(), key=lambda p:-sum(p[1].values()))
    ])
    yield "### Regions"
    yield ""
    yield f"The busiest mapped region in each tick accounted for {percentage(hottest,total_busy)} of all measured busy time, summed across ticks. Percentiles below include zero-work ticks."
    yield ""
    region_rows = []
    for name, values in sorted(distribution.items(), key=lambda p:-sum(p[1].values())):
        series = [values[t] / 1e6 for t in ticks]
        ns = sum(values.values())
        region_rows.append((name, len(values), f"{statistics.mean(series):.4f}", f"{pctl(series,.50):.4f}", f"{pctl(series,.95):.4f}", percentage(ns,total_busy)))
    yield from table(["Region", "Active ticks", "Mean ms/tick", "P50 ms", "P95 ms", "Total share"], region_rows)
    yield "### First fault sites"
    yield ""
    yield "Blocked time charges a whole unit to its first write, or to its first foreign read when the unit has no write. The count includes every unit with that first access, including reads later superseded by a write."
    yield ""
    rows = []
    for (rw,i), ns in blocked.most_common(50):
        proc, file, line, owner, member, op, target = sites[i]
        field = owner + ("." + member if member else "")
        rows.append((f"{ns/1e6:.2f}",percentage(ns,total_busy),faults[rw,i],f"{target} {rw}",proc,f"{field} ({op})",f"{file}:{line}"))
    yield from table(["Blocked ms","Busy share","Count","Fault","Proc","Field or builtin","Source"],rows)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("trace", type=Path)
    ap.add_argument("--output", type=Path)
    ap.add_argument("--ticks-out", type=Path, help="sparse per-tick region distribution in CSV")
    ap.add_argument("--threads", type=int, nargs="+", default=[1, 2, 4, 8, 16])
    ap.add_argument("--from-wt", type=float, default=-math.inf)
    ap.add_argument("--until-wt", type=float, default=math.inf, help="exclusive world.time bound in ds")
    args = ap.parse_args()
    if min(args.threads) < 1:
        ap.error("thread counts must be positive")
    ticks, units, sites, markers, rects = read_trace(args.trace)
    missing = set(units) - ticks.keys()
    ticks = {t:v for t,v in ticks.items() if args.from_wt <= v[0] < args.until_wt}
    if not ticks:
        ap.error("no completed tick records in the selected range")
    marker_summary = " ".join(
        f"The {name} marker fell at tick {tick:,} (world.time {wt:g} ds)."
        for name, (tick, wt) in markers.items()
    )
    lines = ["# Region profile measurements", "",
             "This first-fault report uses the historical read policy (global reads permitted). For v2 global-read classification, all level writes and repair forecasts, use level_report.py.", "",
             f"{len(ticks):,} tick records, world.time {min(v[0] for v in ticks.values()):g}–{max(v[0] for v in ticks.values()):g} ds. Registered {len(rects)} rectangles. {marker_summary} Excluded {len(missing)} ticks without a closing tick record.", "",
             "The denominator is active scheduler drain and world.Tick wall time, plus any independently measured DM work outside those calls. Sleeping between ticks is excluded. Parent time excludes nested units. The serial residual includes scheduler and profiling overhead.", "",
             "The strict model assigns mapped clean work to workers. The snapshot model also admits mapped read-only units. Regionless units, writes and the residual stay serial. For each tick, the optimistic parallel phase takes the larger of total eligible time divided by N and the largest eligible region. The bound divides total observed time by the sum of serial and parallel phases across ticks. It assumes free snapshots, barriers, and fault prediction.", ""]
    stream = args.ticks_out.open("w", newline="", encoding="utf-8") if args.ticks_out else None
    try:
        sparse = csv.writer(stream) if stream else None
        if sparse:
            sparse.writerow(("partition", "tick", "world_time_ds", "region", "unit_ns", "tick_busy_ns"))
        for fine in [False, True]:
            lines.extend(report(ticks, units, sites, fine, args.threads, sparse))
    finally:
        if stream:
            stream.close()
    content = "\n".join(lines)
    if args.output:
        args.output.write_text(content, encoding="utf-8")
    else:
        import sys
        sys.stdout.reconfigure(encoding="utf-8")
        print(content)


if __name__ == "__main__":
    main()
