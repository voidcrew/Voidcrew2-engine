"""Rank all observed level-write sites and model repairs from a REGION v2 trace."""
import argparse
import csv
import gzip
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from pathlib import Path

from region_report import percentage, table


THREADS = (4, 8, 16)
REPAIRS = (0, 5, 10, 20, "all")


@dataclass
class Unit:
    subsystem: str
    z: int
    ns: int
    reads: bool
    writes: dict
    phase: int


@dataclass
class TraceInfo:
    sites: dict = field(default_factory=dict)
    markers: dict = field(default_factory=dict)
    ticks: int = 0
    start_ds: float | None = None
    end_ds: float | None = None


def units_by_tick(path, info):
    """Keep only one completed tick's units in memory. A truncated trace fails closed."""
    opener = gzip.open if path.suffix == ".gz" else open
    with opener(path, "rt", encoding="utf-8") as stream:
        if stream.readline().rstrip() != "REGION\t2":
            raise ValueError("this report needs REGION v2 with all writes enabled")
        batch = []
        batch_tick = last_tick = None
        for n, line in enumerate(stream, 2):
            tag, *row = line.rstrip("\r\n").split("\t")
            try:
                if tag == "S":
                    number, proc, filename, line_no, owner, member, op, target = row
                    ident = int(number)
                    if ident in info.sites or target not in ("global", "foreign"):
                        raise ValueError("invalid site definition")
                    info.sites[ident] = proc, filename, line_no, owner, member, op, target
                elif tag == "U":
                    tick, ss, _, _, z, _, ns, read, first_write, _, _, global_read, pairs, phase = row
                    tick = int(tick)
                    if batch_tick is not None and tick != batch_tick:
                        raise ValueError("unit belongs to another unclosed tick")
                    batch_tick = tick
                    writes = {}
                    for pair in pairs.split(",") if pairs else ():
                        ident, hits = map(int, pair.split(":"))
                        if ident not in info.sites or ident in writes or hits <= 0:
                            raise ValueError("invalid write site or count")
                        writes[ident] = hits
                    if (writes and int(first_write) not in writes) or (not writes and int(first_write)):
                        raise ValueError("first z-write and write set disagree")
                    batch.append(Unit(ss, int(z), int(ns), bool(int(read) or int(global_read)),
                                      writes, int(phase)))
                elif tag == "T":
                    tick, wt, envelope = row
                    tick, wt, envelope = int(tick), float(wt), int(envelope)
                    if last_tick is not None and tick <= last_tick:
                        raise ValueError("tick IDs must increase")
                    if batch_tick is not None and batch_tick != tick:
                        raise ValueError("tick close and unit IDs disagree")
                    if sum(u.ns for u in batch) > envelope or envelope < 0:
                        raise ValueError("exclusive unit time exceeds the busy envelope")
                    info.ticks += 1
                    if info.start_ds is None:
                        info.start_ds = wt
                    info.end_ds = wt
                    yield envelope, batch
                    last_tick, batch_tick, batch = tick, None, []
                elif tag == "M":
                    name, tick, wt = row
                    info.markers[name] = (int(tick), float(wt))
                elif tag != "B":
                    raise ValueError(f"unknown record {tag}")
            except ValueError as exc:
                raise ValueError(f"{path}:{n}: {exc}") from exc
        if batch or not info.ticks:
            raise ValueError("missing completed tick envelope")
        if "begin" in info.markers and "end" not in info.markers:
            raise ValueError("sample has no end marker")


@dataclass
class Coverage:
    busy: int = 0
    units: int = 0
    n_units: int = 0
    subsystem: dict = field(default_factory=lambda: defaultdict(Counter))
    levels: Counter = field(default_factory=Counter)
    writes: dict = field(default_factory=lambda: defaultdict(Counter))
    raw_writes: dict = field(default_factory=lambda: defaultdict(Counter))
    repair_sites: dict = field(default_factory=dict)
    raw_ids: dict = field(default_factory=lambda: defaultdict(set))

    def record(self, envelope, batch, definitions):
        self.busy += envelope
        self.n_units += len(batch)
        for unit in batch:
            self.units += unit.ns
            self.levels[unit.z] += unit.ns
            ss = self.subsystem[unit.subsystem]
            ss["total"] += unit.ns
            if unit.z:
                ss["mapped"] += unit.ns
                bucket = "writes" if unit.writes else "reads" if unit.reads else "clean"
                ss[bucket] += unit.ns
            distinct = Counter()
            for ident, hits in unit.writes.items():
                if ident not in self.repair_sites:
                    proc, file, line, owner, member, op, _ = definitions[ident]
                    # Missing line metadata cannot safely unify instructions.
                    # A list compound assignment can emit both a field write
                    # and list mutations for the same member on the same line.
                    key = proc, file, line, member, ident if line == "0" else 0
                    self.repair_sites[ident] = key
                    self.raw_ids[key].add(ident)
                distinct[self.repair_sites[ident]] += hits
                add_charge(self.raw_writes[ident], unit, hits, len(unit.writes) == 1)
            for key, hits in distinct.items():
                add_charge(self.writes[key], unit, hits, len(distinct) == 1)


def add_charge(row, unit, hits, sole):
    row["blocked"] += unit.ns
    row["units"] += 1
    row["hits"] += hits
    if unit.z:
        row["mapped"] += unit.ns
        if sole:
            row["sole_mapped"] += unit.ns


def collect(path):
    info = TraceInfo()
    coverage = Coverage()
    for envelope, units in units_by_tick(path, info):
        coverage.record(envelope, units, info.sites)
    if not coverage.busy:
        raise ValueError("zero busy time")
    ranking = sorted(coverage.writes, key=lambda i: (-coverage.writes[i]["blocked"], i))
    return info, coverage, ranking


@dataclass
class Bound:
    eligible: int = 0
    # The per-window time saved, multiplied by N to avoid rounding nanoseconds.
    saved_times_n: Counter = field(default_factory=Counter)
    saved_by_subsystem_8: Counter = field(default_factory=Counter)

    def record(self, groups):
        for (ss, _), levels in groups.items():
            work, largest = sum(levels.values()), max(levels.values())
            self.eligible += work
            for n in THREADS:
                saved = n * work - max(n * largest, work)
                self.saved_times_n[n] += saved
                if n == 8:
                    self.saved_by_subsystem_8[ss] += saved

    def speedup(self, total, n):
        return total * n / (total * n - self.saved_times_n[n])


def forecast(path, ranking, raw_ids, packages=None):
    # Requiring all distinct writes to rank <= k gives the exact result of
    # deleting the same first k sites from every unit's set. Multiplicity is
    # relevant for overhead and counters, but never makes a second blocker.
    ranks = {ident: rank for rank, site in enumerate(ranking, 1) for ident in raw_ids[site]}
    bounds = defaultdict(Bound)
    for _, batch in units_by_tick(path, TraceInfo()):
        groups = defaultdict(lambda: defaultdict(Counter))
        for u in batch:
            if not u.z:
                continue
            required = {ranks[i] for i in u.writes}
            last_blocker = max(required, default=0)
            scenarios = [k for k in REPAIRS if k == "all" or last_blocker <= k]
            if packages:
                scenarios.extend(name for name, sites in packages.items() if required <= sites)
            for k in scenarios:
                for reads in ("snapshot",) if u.reads else ("strict", "snapshot"):
                    groups[k, reads, "tick"]["-", 0][u.z] += u.ns
                    if u.phase:
                        groups[k, reads, "fire"][u.subsystem, u.phase][u.z] += u.ns
        for model, windows in groups.items():
            bounds[model].record(windows)
    return bounds


def targets(info, ids):
    return ", ".join(sorted({info.sites[i][-1] for i in ids}))


def owners(info, ids):
    return sorted({info.sites[i][3] for i in ids})


def ops(info, ids):
    operations = {info.sites[i][5] for i in ids}
    return ", ".join(sorted({"list mutation" if op.startswith("list.") else op for op in operations}))


def write_sites(path, raw_path, info, coverage, ranking):
    metric_cols = ("blocked_ns", "mapped_blocked_ns", "sole_mapped_blocker_ns", "units", "hits")
    def metrics(row):
        return [row[k] for k in ("blocked", "mapped", "sole_mapped", "units", "hits")]
    with path.open("w", newline="", encoding="utf-8") as stream:
        writer = csv.writer(stream)
        writer.writerow(("rank", *metric_cols, "proc", "file", "line", "member", "op_family",
                         "targets", "receiver_types", "raw_site_ids"))
        for rank, key in enumerate(ranking, 1):
            ids = coverage.raw_ids[key]
            writer.writerow((rank, *metrics(coverage.writes[key]), *key[:4], ops(info, ids), targets(info, ids),
                             ", ".join(owners(info, ids)), ",".join(map(str, sorted(ids)))))
    ranks = {ident: rank for rank, key in enumerate(ranking, 1) for ident in coverage.raw_ids[key]}
    with raw_path.open("w", newline="", encoding="utf-8") as stream:
        writer = csv.writer(stream)
        writer.writerow(("raw_rank", "source_rank", "site_id", *metric_cols, "proc", "file",
                         "line", "owner", "member", "op", "target"))
        raw = sorted(coverage.raw_writes, key=lambda i: (-coverage.raw_writes[i]["blocked"], i))
        for n, ident in enumerate(raw, 1):
            writer.writerow((n, ranks[ident], ident, *metrics(coverage.raw_writes[ident]), *info.sites[ident]))


def short(ss):
    return ss.removeprefix("/datum/controller/subsystem/") if ss != "-" else "(outside fire)"


def summary(info, coverage, ranking, bounds, packages=None):
    busy = coverage.busy
    mapped = sum(ns for z, ns in coverage.levels.items() if z)
    yield "# Level profile measurements"
    yield ""
    yield (f"{info.ticks:,} completed tick envelopes cover {busy / 1e6:,.2f} ms of busy time "
           f"(world.time {info.start_ds:g} through {info.end_ds:g} ds). {coverage.n_units:,} "
           f"exclusive awake units have {coverage.units / 1e6:,.2f} ms. Units with a single "
           f"entry level account for {mapped / 1e6:,.2f} ms ({percentage(mapped, busy)}).")
    yield ""
    yield "Sleep and idle waits between ticks are excluded. Scheduler and observer time outside timed units stays serial. Durations include instrumentation costs."
    yield ""
    hits = sum(s["hits"] for s in coverage.writes.values())
    yield (f"{len(ranking):,} shared source write sites produced {hits:,} write-hook observations "
           f"across {len(coverage.raw_writes):,} distinct runtime site IDs. A single DM operation can "
           "reach several hooks.")
    yield ""
    yield "## Time by subsystem"
    yield ""
    yield "Every percentage in this table uses the same denominator, total busy time. The three access columns partition the single-level column by the strongest observed access. Reads include foreign levels and globals. A unit that also writes either goes in the write column."
    yield ""
    subs = sorted(coverage.subsystem.items(), key=lambda item: -item[1]["total"])
    rows = [
        [short(name), f'{s["total"]/1e6:,.2f}', percentage(s["total"], busy)]
        + [percentage(s[key], busy) for key in ("mapped", "clean", "reads", "writes")]
        for name, s in subs
    ]
    residual = busy - coverage.units
    rows.append(["Outside units", f"{residual/1e6:,.2f}", percentage(residual, busy), "—", "—", "—", "—"])
    total = sum(coverage.subsystem.values(), Counter())
    rows.append(["Total", f"{busy/1e6:,.2f}", "100.00%"]
                + [percentage(total[k], busy) for k in ("mapped", "clean", "reads", "writes")])
    yield from table(["Subsystem", "Busy ms", "All", "Single level", "Local only",
                      "Also reads shared", "Writes shared"], rows)
    yield "## Entry levels"
    yield ""
    yield from table(["Level", "Exclusive ms", "Busy share"], [
        [str(z) if z else "No level", f"{ns/1e6:,.2f}", percentage(ns, busy)]
        for z, ns in coverage.levels.most_common()
    ])
    yield "## Whole-tick speedup ceilings"
    yield ""
    yield ("The fire model opens one parallel window per actual subsystem fire slice. Each level has "
           "one serial queue in that window. Global units and work outside fires stay serial. "
           "The tick-wide sensitivity model permits all mapped units of one tick to overlap. It "
           "relaxes the fire barriers and includes mapped work outside fires. Both charge each window "
           "the larger of its largest level and eligible work divided by thread count.")
    yield ""
    yield ("The strict model admits only units with no observed shared reads and no unrepaired writes. "
           "The snapshot model permits shared reads against a frozen view, assuming readers can "
           "accept that view. To model repairs, remove the same top-ranked write sites everywhere. "
           "A unit stays serial while it has any remaining write blocker. Every other part of the "
           "recorded cost stays in the denominator. These estimates assume zero synchronization, "
           "snapshot, dispatch, replay and merge costs, plus advance knowledge of access sets.")
    yield ""
    if packages:
        for name, sites in packages.items():
            yield f"The {name} package repairs source ranks {', '.join(map(str, sorted(sites)))}."
        yield ""
    scenarios = (*REPAIRS, *(packages or {}))
    for schedule in ("fire", "tick"):
        yield "### " + ("Subsystem fire windows" if schedule == "fire" else "One window per tick")
        yield ""
        rows = []
        for k in scenarios:
            for reads in ("strict", "snapshot"):
                bound = bounds[k, reads, schedule]
                rows.append([k, reads, percentage(bound.eligible, busy)]
                            + [f"{bound.speedup(busy, n):.5f}×" for n in THREADS])
        yield from table(["Write sites repaired", "Reads", "Eligible busy share",
                          *[f"{n} threads" for n in THREADS]], rows)
    yield "## Maximum time that eight workers could save by subsystem"
    yield ""
    yield ("Each entry is the reduction in busy time in the subsystem-fire snapshot model. "
           "The last column admits every mapped unit inside a fire. It measures the opportunity "
           "for cross-level overlap even if all shared writes could be repaired.")
    yield ""
    keys = scenarios
    all_savings = bounds["all", "snapshot", "fire"].saved_by_subsystem_8
    yield from table(["Subsystem", *[f"{k} repaired (ms)" for k in keys]], [
        [short(ss), *[f"{bounds[k, 'snapshot', 'fire'].saved_by_subsystem_8[ss]/8e6:.3f}"
                       for k in keys]]
        for ss, maximum in all_savings.most_common() if maximum
    ])
    yield "## Largest shared write blockers"
    yield ""
    yield ("Each site receives the entire exclusive duration of each unit that hit it once or more, "
           "including units without a level. Rows can overlap. The sole mapped column counts mapped "
           "units whose only observed write blocker is that site. A repair site groups a DM proc, "
           "source line and member across receiver subtypes and target levels. Field and list hooks "
           "at that location make one repair. Distinct operations on the same "
           "line/member can be inseparable at this debug-line resolution. The raw-site CSV retains "
           "all individual operations, receiver classes and global/foreign labels.")
    yield ""
    rows = []
    for rank, key in enumerate(ranking[:20], 1):
        proc, file, line, member, _ = key
        ids = coverage.raw_ids[key]
        receiver = owners(info, ids)
        field_name = receiver[0] if len(receiver) == 1 else f"{len(receiver)} receiver types"
        if member:
            field_name += "." + member
        r = coverage.writes[key]
        rows.append([rank, f'{r["blocked"]/1e6:,.2f}', f'{r["mapped"]/1e6:,.2f}',
                     f'{r["sole_mapped"]/1e6:,.2f}', f'{r["units"]:,}', f'{r["hits"]:,}',
                     targets(info, ids), f"{field_name} ({ops(info, ids)})", proc, f"{file}:{line}"])
    yield from table(["Rank", "Blocked ms", "Mapped ms", "Sole mapped ms",
                      "Units", "Hits", "Target", "Member", "Proc", "DM source"], rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path, help="plain .tsv or .tsv.gz")
    parser.add_argument("--output", required=True, type=Path, help="Markdown summary")
    parser.add_argument("--sites", required=True, type=Path, help="full ranked source write-site CSV")
    parser.add_argument("--raw-sites", required=True, type=Path, help="full runtime site CSV")
    parser.add_argument("--package", action="append", default=[], metavar="NAME=RANK,RANK",
                        help="also model a source-reviewed set of repairs by source rank")
    args = parser.parse_args()
    info, coverage, ranking = collect(args.trace)
    packages = {}
    for item in args.package:
        try:
            name, ranks = item.split("=", 1)
            selected = {int(s) for s in ranks.split(",")}
            if not name or name in packages or name in map(str, REPAIRS) or not all(1 <= s <= len(ranking) for s in selected):
                raise ValueError
        except ValueError:
            parser.error(f"invalid or duplicate package {item!r}")
        packages[name] = selected
    bounds = forecast(args.trace, ranking, coverage.raw_ids, packages)
    write_sites(args.sites, args.raw_sites, info, coverage, ranking)
    args.output.write_text("\n".join(summary(info, coverage, ranking, bounds, packages)) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
