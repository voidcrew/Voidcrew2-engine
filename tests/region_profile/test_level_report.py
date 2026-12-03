"""Run with python tests/region_profile/test_level_report.py."""
import sys
import unittest
from pathlib import Path
from unittest.mock import mock_open, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools" / "scripts"))
from level_report import collect, forecast


def sample():
    rows = [["REGION", 2], ["M", "begin", 1, 0]]
    sites = [(10, "queue", "list.cut"), (10, "queue", "field"),
             (20, "b", "field"), (30, "c", "field")]
    sites.extend((number, str(number), "field") for number in (40, 50, 60, 70))
    for ident, (line, member, op) in enumerate(sites, 1):
        rows.append(["S", ident, "work", "fixture.dm", line, "controller", member, op, "global"])

    def unit(level, ns, pairs="", global_read=0, phase=1):
        first = pairs.split(":")[0] if pairs else 0
        rows.append(["U", 1, "test" if phase else "-", "Object", "run", level, 0, ns,
                     0, first, 0, first, global_read, pairs, phase])

    unit(1, 60, "1:2,2:3")       # List mutation and field hook at one compound assignment.
    unit(2, 80, "3:1,4:1")       # Lower-ranked C blocks the unit after B is repaired.
    unit(3, 20, global_read=3)
    unit(4, 20)
    unit(1, 50, phase=2)         # Same tick and subsystem, different fire.
    unit(2, 100, phase=0)        # Outside any subsystem fire.
    unit(0, 85, "1:1,3:1")
    for ident in range(5, 9):
        unit(0, 100, f"{ident}:1")
    rows.extend([["T", 1, 0, 1000], ["M", "end", 1, 1]])
    return "\n".join("\t".join(map(str, row)) for row in rows) + "\n"


class LevelReport(unittest.TestCase):
    def test_overlapping_writes_global_reads_and_barriers(self):
        path = Path("sample.tsv")
        with patch("builtins.open", mock_open(read_data=sample())):
            _, coverage, ranking = collect(path)
            bounds = forecast(path, ranking, coverage.raw_ids, {"BC": {1, 7}})
        ranked = [key[3] for key in ranking]
        self.assertEqual(ranked[:2], ["b", "queue"])
        self.assertEqual(ranked[-1], "c")
        queue = coverage.writes[ranking[1]]
        self.assertEqual((queue["blocked"], queue["sole_mapped"], queue["hits"]), (145, 60, 6))
        self.assertEqual(coverage.subsystem["test"]["reads"], 20)
        self.assertEqual(coverage.busy - coverage.units, 185)
        self.assertEqual(bounds[0, "strict", "fire"].saved_times_n[8], 0)
        for repairs, savings in ((0, 20), (5, 40), (10, 100), (20, 100), ("all", 100)):
            bound = bounds[repairs, "snapshot", "fire"]
            self.assertEqual(bound.saved_times_n[8], 8 * savings)
            self.assertAlmostEqual(bound.speedup(1000, 8), 1000 / (1000 - savings))
        self.assertEqual(bounds[0, "snapshot", "tick"].saved_times_n[8], 8 * 90)
        self.assertEqual(bounds["BC", "snapshot", "fire"].saved_times_n[8], 8 * 40)

    def test_incomplete_trace_is_rejected(self):
        incomplete = sample().split("M\tend")[0]
        with patch("builtins.open", mock_open(read_data=incomplete)):
            with self.assertRaisesRegex(ValueError, "end marker"):
                collect(Path("partial.tsv"))


if __name__ == "__main__":
    unittest.main()
