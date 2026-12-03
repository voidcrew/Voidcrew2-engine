"""Check Windows launch receipts without opening a listener or starting a game."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/scripts"))
import serve
from winproc import popen


@unittest.skipUnless(os.name == "nt", "uses Windows process handles")
class ExitReceipts(unittest.TestCase):
    def check_exit(self, command, deadline, expected_code, expected_reason, replacement=False):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            pidfile, sidecar, stderr = (folder / n for n in ("receipt.json", "jobs.exit.log", "engine.err"))
            with stderr.open("w") as err:
                with popen([sys.executable, "-I", "-B", "-c", command], stdout=subprocess.DEVNULL,
                           stderr=err, stdin=subprocess.DEVNULL) as child:
                    try:
                        # A rapid exit can precede setup of its detached observer.
                        if deadline is None:
                            child.wait(timeout=10)
                        owner = -1 if replacement else child.pid
                        pidfile.write_text(json.dumps({"pid": owner}))
                        with serve.start_process_watcher(child, pidfile, deadline, sidecar, err) as watcher:
                            self.assertEqual(watcher.wait(timeout=10), 0)
                        self.assertEqual(child.wait(timeout=10), expected_code)
                    finally:
                        if child.poll() is None:
                            child.kill()
            row = sidecar.read_text().strip()
            self.assertIn(f"pid={child.pid} exit_code={expected_code} hex=0x{expected_code:08x}", row)
            self.assertIn(f"reason={expected_reason}", row)
            self.assertEqual(stderr.read_text().strip(), row)
            self.assertEqual(pidfile.exists(), replacement)

    def test_already_exited_child(self):
        self.check_exit("raise SystemExit(37)", None, 37, "process signaled")

    def test_watchdog_deadline(self):
        self.check_exit("import time; time.sleep(60)", time.time() + .3, 1, "serve.py wall deadline")

    def test_replacement_receipt_survives(self):
        self.check_exit("raise SystemExit(0)", None, 0, "process signaled", replacement=True)


if __name__ == "__main__":
    unittest.main()
