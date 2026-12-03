"""Validate references, accounting identities and rankings in a generated matrix."""
from functools import lru_cache
import csv
import re

from catalog import ROOT


def check(out,game,rows,ranked):
    @lru_cache(None)
    def length(path):
        root = game if path.startswith("game/") else ROOT
        with (root/path.removeprefix("game/")).open("rb") as f:
            return sum(1 for _ in f)

    checked = set()
    def location(text):
        for match in re.finditer(r"(?:^| \| |\s)((?:game/|tools/|src/|tests/|docs/)[^|:\t\n]*?):(\d+)(?=$|\s)",text):
            path,num = match.groups()
            pair = path,int(num)
            if pair not in checked:
                if not 0<pair[1]<=length(path):
                    raise ValueError(f"Evidence outside file: {path}:{num}")
                checked.add(pair)

    with (out/"matrix.tsv").open(encoding="utf8",newline="") as f:
        table = list(csv.DictReader(f,delimiter="\t"))
    if len(table)!=len(rows) or len({r["id"] for r in table})!=len(rows):
        raise ValueError("Duplicate or missing matrix ids")
    for r in table:
        for key in ("source","engine_evidence","test_evidence","game_examples","observer_evidence","read_example","write_example","default_example"):
            location(r[key])
        n = int(r["game_sites"] or "0")
        if any(int(r[k] or "0")>n for k in ("game_files","read_sites","write_sites","default_sites")):
            raise ValueError("Inconsistent counts for "+r["id"])
        if r["engine"] and not r["engine_evidence"] or n and not r["game_examples"]:
            raise ValueError("Missing positive evidence for "+r["id"])
        if r["needs_client"]=="yes" and not r["observer_evidence"]:
            raise ValueError("Missing observer rationale for "+r["id"])
        if r["tests"] and len(r["test_evidence"].split(" | "))!=int(r["tests"]):
            raise ValueError("Test count/evidence mismatch for "+r["id"])
    with (out/"gaps.md").open(encoding="utf8") as f:
        ids = [m[1] for line in f if (m:=re.match(r"^\d+\. `([^`]+)`",line))]
    if ids!=[r.id for r in ranked]:
        raise ValueError("Ranking and matrix disagree")
    return len(checked)
