"""Time a compiled plain_dm.dmb on one Windows runtime. Run inside your probe gate.

Compile plain_dm.dme once. Pass the same --dmb for every arm. Supply a 32-bit
rust_g.dll for DreamDaemon (--stock), or rust_g64.dll for RustDream. Use a new
--out for each run. --scratch is the parent directory for a private working copy.
"""
import argparse
from hashlib import file_digest
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time


EXPECTED = {
    "arithmetic": 1239, "call_0": 60000, "call_1": 210000, "call_4": 210000,
    "parent_chain": 210000, "datum_field": 210000, "atom_field": 210000,
    "list_append": 60000, "list_index": 468, "list_in": 60000, "assoc_get_set": 210000,
    "list_iteration": 1000, "istype": 60000, "text": 274250, "range": 135000,
    "view": 135000, "locate": 510000, "create_delete": 208000, "signal_register": 5000,
    "signal_one": 16000, "signal_two": 48000, "schedule": 3000,
}


def sha(path):
    with path.open("rb") as stream:
        return file_digest(stream, "sha256").hexdigest()


def read_rows(path, focus):
    cases = [focus] * 16 if focus else list(EXPECTED)
    rows = []
    for line, case in zip(path.read_text().splitlines(), cases, strict=True):
        label, elapsed, work = line.split("\t")
        us = float(elapsed)
        if case != label or float(work) != EXPECTED[case] or not us > 0:
            raise ValueError(f"invalid sample for {case}: {line}")
        rows.append({"case": case, "us": us, "checksum": EXPECTED[case]})
    return rows


def measure(work, dest, exe, stock, timer, port, focus, sampler):
    (work / "timer-library.txt").write_text(timer.name, encoding="ascii")
    if focus:
        (work / "focus.txt").write_text(focus, encoding="ascii")
    shutil.copyfile(timer, work / timer.name)
    if stock:
        args = [exe, "plain_dm.dmb", str(port), "-ip", "127.0.0.1", "-invisible",
                "-private", "-nowebclient", "-close", "-trusted"]
    else:
        args = [exe, "plain_dm.dmb", "--listen", f"127.0.0.1:{port}", "--auto", "--quiet",
                "-trusted", "--boot-max-rss-mib", "1024", "--boot-wall-limit", "120"]
    env = {k: v for k, v in os.environ.items() if not k.startswith(("RUSTYOND_", "RUSTDREAM_"))}
    hidden = dict(stdin=subprocess.DEVNULL, creationflags=subprocess.CREATE_NO_WINDOW)
    with (dest / "console.log").open("wb") as log, subprocess.Popen(
            args, cwd=work, stdout=log, stderr=subprocess.STDOUT, env=env, **hidden) as child:
        observer = None
        try:
            if sampler:
                observer = subprocess.Popen([sampler, str(child.pid), dest/"stacks.tsv", exe.parent], **hidden)
            deadline = time.monotonic() + 125
            done = work / "complete.txt"
            while not done.exists() and child.poll() is None and time.monotonic() < deadline:
                time.sleep(.03)
            if not done.is_file():
                raise RuntimeError(f"world did not complete, see {dest/'console.log'}")
            try:
                child.wait(2)
            except subprocess.TimeoutExpired:
                pass
        finally:
            if child.poll() is None:
                child.kill()
            child.wait()
            if observer:
                try:
                    observer.wait(10)
                finally:
                    if observer.poll() is None:
                        observer.kill()
                        observer.wait()
    return {"pid": child.pid, "exit": child.returncode, "cases": read_rows(work/"rows.tsv", focus)}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    for flag in ["exe", "dmb", "timer", "out", "scratch"]:
        ap.add_argument("--" + flag, type=Path, required=True)
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--stock", action="store_true")
    ap.add_argument("--focus", choices=EXPECTED)
    ap.add_argument("--sampler", type=Path, help="optional native_sample.exe for engine runs")
    a = ap.parse_args()
    if a.stock and a.sampler:
        ap.error("native_sample requires a 64-bit engine process")
    dest = a.out.resolve()
    dest.mkdir(parents=True, exist_ok=False)
    a.scratch.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=a.scratch, prefix="plain-dm-") as scratch:
        work = Path(scratch)
        shutil.copyfile(a.dmb, work/"plain_dm.dmb")
        receipt = measure(work, dest, a.exe.resolve(), a.stock, a.timer.resolve(), a.port, a.focus, a.sampler)
    receipt.update(exe=sha(a.exe), dmb=sha(a.dmb), timer=sha(a.timer))
    (dest/"rows.json").write_text(json.dumps(receipt, indent=2))
    print(f"{len(receipt['cases'])} samples in {dest}")


if __name__ == "__main__":
    main()

