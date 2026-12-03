"""Check a REGION v2 trace from regions.dme compiled with -DALL_WRITES_FIXTURE."""
import csv
import sys
from pathlib import Path

with Path(sys.argv[1]).open(encoding="utf-8") as stream:
    rows = csv.reader(stream, delimiter="\t")
    assert next(rows) == ["REGION", "2"]
    sites, units = {}, []
    for row in rows:
        if row[0] == "S":
            sites[int(row[1])] = row[2:]
        elif row[0] == "U":
            units.append(row)

fire, = [row for row in units if row[3] == "Fire"]
assert int(fire[-1]) > 0
ai, = [row for row in units if row[4].endswith("/SelectBehaviors")]
assert ai[2:4] == [fire[2], "Object"] and ai[5:7] == ["1", "1"]
assert ai[-1] == fire[-1]
assert sites[int(ai[-3])][-1] == "global"
writes = {int(site): int(count) for site, count in (pair.split(":") for pair in ai[-2].split(","))}
assert int(ai[9]) in writes and all(count >= 1 for count in writes.values())
assert any(sites[site][3:5] == ["/datum/ai_controller", "plans"] for site in writes)
foreign_scores = [sites[site] for site in writes if sites[site][4] == "score" and sites[site][-1] == "foreign"]
globals_written = [sites[site] for site in writes if sites[site][4] == "shared_score"]
assert foreign_scores and len({site[2] for site in globals_written}) == 2
assert all(site[3] == "global" and site[-1] == "global" for site in globals_written)
clean, = [row for row in units if row[4].endswith("/local_worker/proc/process")]
assert clean[-2] == "" and clean[-1] == fire[-1]
print("Region all-write fixture passed")
