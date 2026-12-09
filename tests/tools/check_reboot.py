"""Compare deferred world.Reboot and sleeping world.Del with DreamDaemon."""

import argparse
import os
from pathlib import Path
import shutil
import socket
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/scripts"))
import winproc


def run_world(engine, executable, directory, source, long_del, long_shutdown, repeat, no_parent, port):
    shutil.copyfile(source, directory / "reboot.dmb")
    if not port:
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
    command = [str(executable), "reboot.dmb"]
    if engine == "dd":
        command += [str(port), "-ip", "127.0.0.1", "-safe", "-invisible", "-nowebclient"]
    else:
        command += ["--auto", "--quiet", "--listen", f"127.0.0.1:{port}"]
    parameters = [name + "=1" for name, enabled in (("long_del", long_del),
                  ("long_shutdown", long_shutdown), ("repeat", repeat), ("no_parent", no_parent)) if enabled]
    if parameters:
        command += ["-params", "&".join(parameters)]
    with (directory / "server.txt").open("w", encoding="utf-8") as log:
        process = winproc.popen(command, cwd=directory, stdout=log, stderr=log)
        try:
            code = process.wait(timeout=50 if long_del or long_shutdown else 15)
            if code:
                raise RuntimeError(f"{engine} exited with {code}")
        finally:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=5)
    return (directory / "reboot.txt").read_text(encoding="utf-8-sig").splitlines()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine", choices=("dd", "both"), default="both")
    parser.add_argument("--runtime", type=Path, default=None)
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--long-del", action="store_true")
    parser.add_argument("--long-shutdown", action="store_true")
    parser.add_argument("--repeat", action="store_true")
    parser.add_argument("--no-parent", action="store_true")
    args = parser.parse_args()
    byond = Path(os.environ.get("BYOND_BIN", "C:/Program Files (x86)/BYOND/bin"))
    compiler = byond / ("dm.exe" if os.name == "nt" else "DreamMaker")
    daemon = byond / ("dd.exe" if os.name == "nt" else "DreamDaemon")
    runtime = args.runtime or (ROOT / "target/release" / ("byond-dmb.exe" if os.name == "nt" else "byond-dmb"))
    with tempfile.TemporaryDirectory(prefix="rustdream-reboot-") as temporary:
        work = Path(temporary)
        shutil.copyfile(ROOT / "tests/tools/reboot/reboot.dme", work / "reboot.dme")
        result = winproc.run([str(compiler), "reboot.dme"], cwd=work,
                             capture_output=True, text=True, timeout=30)
        if result.returncode:
            raise RuntimeError((result.stdout + result.stderr)[-2500:])
        engines = {"dd": daemon}
        if args.engine == "both":
            engines["rustdream"] = runtime
        results = {}
        for offset, (engine, executable) in enumerate(engines.items()):
            directory = work / engine
            directory.mkdir()
            p = (args.port + offset) if args.port else 0
            results[engine] = run_world(engine, executable, directory, work / "reboot.dmb", args.long_del, args.long_shutdown, args.repeat, args.no_parent, p)
        if args.engine == "dd":
            print("\n".join(results["dd"]))
        elif results["dd"] != results["rustdream"]:
            raise RuntimeError(f"DreamDaemon: {results['dd']!r}\nRustDream: {results['rustdream']!r}")
        else:
            print("PASS: deferred reboot, proc return order, sleeping Del and fresh world.New")


if __name__ == "__main__":
    main()
