#!/usr/bin/env python3
"""Does stock DreamDaemon send every repeated world.Export GET to the server?

The stock front door (tools/door/door.dm) fetches the engine issuer's /challenge with the
same URL on every visit. This check runs tests/probes_diff/exporttwice on dd.exe against a
stub that answers each request with a new body and the issuer's own headers, and reports
which calls reached the stub.

    python tests/tools/check_export_twice.py compile --work <fresh folder>
    python tests/tools/check_export_twice.py run --work <same folder> --port 30885 --stub-port 30886 --out receipt.json

Run `compile` through the gate's cargo slot and `run` through its probe slot. Exit code 0
means the run finished; read "verdict" in the receipt for the answer.
"""

import argparse
import json
import os
import shutil
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "scripts"))
import winproc  # noqa: E402

PROBE = ROOT / "tests" / "probes_diff" / "exporttwice"
SHARED = ROOT / "tests" / "probes_diff" / "_shared" / "oracle.dm"


def byond_bin():
    return Path(os.environ.get("BYOND_BIN", "C:/Program Files (x86)/BYOND/bin"))


def compile_probe(work):
    world = work / "exporttwice"
    shared = work / "_shared"
    world.mkdir(parents=True)
    shared.mkdir()
    for name in ("exporttwice.dm", "exporttwice.dme"):
        shutil.copyfile(PROBE / name, world / name)
    shutil.copyfile(SHARED, shared / "oracle.dm")
    result = winproc.run([str(byond_bin() / "dm.exe"), "exporttwice.dme"], cwd=world,
                         capture_output=True, text=True)
    print(result.stdout.strip())
    if result.returncode or not (world / "exporttwice.dmb").is_file():
        raise SystemExit("compile failed")


class Stub(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    seen = []
    lock = threading.Lock()

    def do_GET(self):
        with self.lock:
            number = len(self.seen) + 1
            self.seen.append({"n": number, "path": self.path,
                              "if_modified_since": self.headers.get("If-Modified-Since"),
                              "if_none_match": self.headers.get("If-None-Match"),
                              "cache_control": self.headers.get("Cache-Control"),
                              "user_agent_present": bool(self.headers.get("User-Agent"))})
        body = f"{number:064x}".encode("ascii")
        self.send_response(200, "OK")
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        if self.path.startswith("/challenge"):
            # The engine issuer's reply headers (src/net/door.rs, serve_request).
            self.send_header("Cache-Control", "no-store")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.close_connection = True

    def log_message(self, *_):
        pass


def run_probe(args):
    world = args.work / "exporttwice"
    oracle = world / "oracle_exporttwice.txt"
    oracle.unlink(missing_ok=True)
    server = HTTPServer(("127.0.0.1", args.stub_port), Stub)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    (world / "exporttwice_port.txt").write_text(str(args.stub_port), encoding="ascii")
    (world / "exporttwice_gap.txt").write_text(str(args.gap), encoding="ascii")
    cmd = [str(byond_bin() / "dd.exe"), "exporttwice.dmb", str(args.port), "-ip", "127.0.0.1",
           "-ports", str(args.port), "-nowebclient", f"-{args.mode}", "-invisible"]
    out = (world / "dd_stdout.txt").open("w")
    err = (world / "dd_stderr.txt").open("w")
    proc = winproc.popen(cmd, cwd=world, stdout=out, stderr=err, stdin=winproc.subprocess.DEVNULL)
    deadline = time.monotonic() + args.timeout + args.gap / 10
    text = None
    try:
        while time.monotonic() < deadline and proc.poll() is None:
            if oracle.is_file() and oracle.stat().st_size:
                time.sleep(0.3)
                text = oracle.read_text(encoding="utf-8", errors="replace").strip()
                break
            time.sleep(0.15)
    finally:
        if proc.poll() is None:
            proc.kill()  # our own child, by handle
        proc.wait(timeout=10)
        out.close()
        err.close()
        server.shutdown()
    seen = list(Stub.seen)
    groups = {}
    if text and text.startswith("T1=done|"):
        for part in text.removeprefix("T1=done|").split("|"):
            name, _, values = part.partition("=")
            groups[name] = values.split(",")
    by_path = {}
    for row in seen:
        by_path.setdefault(row["path"], []).append(row["n"])
    receipt = {
        "mode": args.mode, "gap_deciseconds": args.gap, "oracle": text,
        "requests_seen_by_stub": seen,
        "requests_per_path": {path: len(ns) for path, ns in by_path.items()},
        "bodies": groups,
        # A repeated body or a request the stub never saw means an answer was reused.
        "verdict": {name: ("each call got a fresh answer" if len(set(values)) == len(values) and "null" not in values
                           else "an answer was repeated or a call failed")
                    for name, values in groups.items()} if groups else "no oracle written",
        "dd_exit": proc.returncode,
    }
    print(json.dumps(receipt, indent=1))
    if args.out:
        args.out.write_text(json.dumps(receipt, indent=1), encoding="utf-8")
    return 0 if text else 1


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("stage", choices=("compile", "run"))
    ap.add_argument("--work", type=Path, required=True)
    ap.add_argument("--port", type=int, default=30885, help="dd.exe's own port")
    ap.add_argument("--stub-port", type=int, default=30886)
    ap.add_argument("--gap", type=int, default=0, help="deciseconds between the second and third call")
    ap.add_argument("--mode", choices=("safe", "trusted"), default="safe", help="the door runs -safe")
    ap.add_argument("--timeout", type=float, default=40)
    ap.add_argument("--out", type=Path)
    args = ap.parse_args()
    if args.stage == "compile":
        compile_probe(args.work)
        return 0
    return run_probe(args)


if __name__ == "__main__":
    sys.exit(main())
