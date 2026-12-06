"""Watchdog regression: low proc throughput can still be healthy boot progress."""

from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/scripts"))
from watch_boot import StallMonitor


class StallMonitorTests(unittest.TestCase):
    def test_slow_sleeping_boot_keeps_advancing_ticks(self):
        monitor = StallMonitor(500, 30)
        for now in range(120):
            self.assertFalse(monitor.stalled({"tick": now, "object_slots": 100}, 150, now))

    def test_native_allocations_count_as_progress_without_dm_calls(self):
        monitor = StallMonitor(500, 30)
        for now in range(120):
            self.assertFalse(monitor.stalled({"tick": 518, "object_slots": 100 + now // 20}, 0, now))

    def test_true_flat_stall_and_recovery(self):
        monitor = StallMonitor(500, 30)
        vm = {"tick": 518, "object_slots": 100, "live_objects": 90}
        self.assertFalse(monitor.stalled(vm, 0, 0))
        self.assertFalse(monitor.stalled(vm, 0, 29))
        self.assertTrue(monitor.stalled(vm, 0, 30))
        self.assertFalse(monitor.stalled(vm, 1000, 31))
        self.assertFalse(monitor.stalled(vm, 0, 32))
        self.assertTrue(monitor.stalled(vm, 0, 62))
        self.assertFalse(monitor.stalled({**vm, "live_objects": 89}, 0, 63))


if __name__ == "__main__":
    unittest.main()
