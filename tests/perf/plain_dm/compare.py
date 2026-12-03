"""Print a stock-relative Markdown table from the JSON receipts made by run.py.

python compare.py "stock=results/*-stock/rows.json" "engine=results/*-engine/rows.json"
"""
import argparse
from glob import glob
import json
from pathlib import Path
from statistics import median

from run import EXPECTED


def read_arm(pattern):
    paths = sorted(glob(pattern))
    if len(paths) < 3:
        raise ValueError(f"expected at least three receipts matching {pattern}, found {len(paths)}")
    timings = {case: [] for case in EXPECTED}
    identities = set()
    for path in paths:
        receipt = json.loads(Path(path).read_text(encoding="utf-8"))
        identities.add((receipt["dmb"], receipt["exe"], receipt["timer"]))
        for (label, checksum), row in zip(EXPECTED.items(), receipt["cases"], strict=True):
            if row["case"] != label or row["checksum"] != checksum or not row["us"] > 0:
                raise ValueError(f"invalid benchmark row for {label} in {path}")
            timings[label].append(row["us"] / 1000)
    if len(identities) != 1:
        raise ValueError(f"mixed executable, DMB or timer in {pattern}")
    return identities.pop()[0], {label: median(ms) for label, ms in timings.items()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("arms", nargs="+", metavar="NAME=GLOB")
    args = parser.parse_args()
    times = {}
    dmb_hashes = set()
    for arm in args.arms:
        name, separator, pattern = arm.partition("=")
        if not separator or not name or name in times:
            parser.error(f"expected a unique NAME=GLOB, got {arm}")
        dmb, times[name] = read_arm(pattern)
        dmb_hashes.add(dmb)
    if len(dmb_hashes) != 1:
        parser.error("all arms must run the same compiled benchmark")
    if "stock" not in times or len(times) < 2:
        parser.error("include stock and at least one engine arm")
    engines = [name for name in times if name != "stock"]
    headings = ["Case", "stock ms", *[name + " ms" for name in engines],
                *[name + " / stock" for name in engines]]
    print("| " + " | ".join(headings) + " |")
    print("| --- |" + " ---: |" * (len(headings) - 1))
    for case in EXPECTED:
        stock = times["stock"][case]
        values = [times[engine][case] for engine in engines]
        cells = [case, f"{stock:.3f}", *[f"{ms:.3f}" for ms in values], *[f"{ms/stock:.2f}x" for ms in values]]
        print("| " + " | ".join(cells) + " |")


if __name__ == "__main__":
    main()
