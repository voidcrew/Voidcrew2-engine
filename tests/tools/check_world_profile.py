"""Compare realtime profiler suspension/accounting with native DreamDaemon."""
import os
from pathlib import Path
import shutil
import socket
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/scripts"))
import winproc


def main():
    byond = Path(os.environ.get("BYOND_BIN", r"C:\Program Files (x86)\BYOND\bin"))
    observed = {}
    with tempfile.TemporaryDirectory(prefix="rustdream-profile-") as temporary:
        work = Path(temporary)
        shutil.copyfile(ROOT / "tests/dd_worlds/worldprofile/worldprofile.dme", work / "worldprofile.dme")
        compiled = winproc.run([str(byond / "dm.exe"), "worldprofile.dme"], cwd=work, capture_output=True, text=True)
        if compiled.returncode:
            raise RuntimeError((compiled.stdout + compiled.stderr)[-2000:])
        for engine in ("dd", "rustdream"):
            directory = work / engine
            directory.mkdir()
            shutil.copyfile(work / "worldprofile.dmb", directory / "worldprofile.dmb")
            with socket.socket() as reserve:
                reserve.bind(("127.0.0.1", 0))
                port = reserve.getsockname()[1]
            if engine == "dd":
                command = [str(byond / "dd.exe"), "worldprofile.dmb", str(port), "-ip", "127.0.0.1", "-safe", "-invisible", "-nowebclient"]
            else:
                command = [str(ROOT / "target/release/byond-dmb.exe"), "worldprofile.dmb", "--auto", "--quiet", "--listen", f"127.0.0.1:{port}"]
            with (directory / "server.txt").open("w") as log:
                process = winproc.popen(command, cwd=directory, stdout=log, stderr=log)
                try:
                    deadline = time.monotonic() + 15
                    while not (directory / "done.txt").exists():
                        if process.poll() is not None or time.monotonic() >= deadline:
                            raise RuntimeError(f"{engine} did not finish: " + (directory / "server.txt").read_text(errors="replace")[-2000:])
                        time.sleep(0.05)
                    observed[engine] = (directory / "profile.txt").read_text(encoding="utf-8-sig").strip()
                    print(f"{engine}: {observed[engine]}", flush=True)
                finally:
                    if process.poll() is None:
                        process.kill()
                    process.wait(timeout=5)
        if observed["dd"] != observed["rustdream"]:
            raise AssertionError(f"Profiler differs: {observed}")
        print("PASS: realtime profiler accounting")


if __name__ == "__main__":
    main()
