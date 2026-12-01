"""Check the real VM trace from regions.dme (see docs/DEBUGGING.md)."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools" / "scripts"))
from region_report import read_trace, report

ticks, units, sites, _, bounds = read_trace(Path(sys.argv[1]))
assert len(bounds) == 2
rows = {u[2].split("/")[2]: u for batch in units.values() for u in batch if u[1] == "Object"}
assert set(rows) == {"local_worker", "reader", "writer", "list_writer"}
assert all(row[0] == "/datum/controller/subsystem/example" and row[3:5] == (1, 1) for row in rows.values())
assert rows["local_worker"][6:] == (0, 0, 0, 0)
r = rows["reader"][6:]
assert (r[0], r[1], r[3]) == (0, 0, 0) and sites[r[2]][4] == "score"
w = rows["writer"][6:]
assert all(i and sites[i][4] == "score" and sites[i][-1] == "foreign" for i in w)
w = rows["list_writer"][6:]
assert w[0] == w[2] == 0 and w[1] == w[3] != 0
assert sites[w[1]][3:5] == ["/datum/controller/subsystem/example", "bookkeeping"]
assert sites[w[1]][-1] == "global"
for fine in (False, True):
    result = "\n".join(report(ticks, units, sites, fine, [1, 8], None))
    assert "1.0000×" in result
print("Region fixture passed")
