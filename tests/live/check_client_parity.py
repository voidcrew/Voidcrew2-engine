"""Check the public application messages of the client_parity miniature."""
import argparse
from contextlib import ExitStack
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
from pathlib import Path
import os
import re
import subprocess
import sys
import threading
import time

from check_client_features import run, winproc

CORE = Path("C:/Program Files (x86)/BYOND/bin/byondcore.dll")
DEBUGGER = Path("C:/Program Files (x86)/Windows Kits/10/Debuggers/x86/cdb.exe")
CORE_SHA = "4a621c50c62d38f29bcc1619cee6d17a2e27d9e4fbf793eec2b3bb151d77da04"

# Application case bodies in 516.1689. These are installed only after this
# miniature has written its first marker on the admitted hidden desktop.
CASES = {
    0x07: 0x3f730, 0x08: 0x3f722, 0x26: 0x3f2e0, 0x38: 0x40c9f,
    0x70: 0x40d53, 0x9f: 0x3ab7c, 0xa7: 0x4009e, 0xa8: 0x402ac,
    0xb1: 0x4037c, 0xb2: 0x403c8, 0xb4: 0x4019f,
}


def debugger_script():
    commands = []
    for typ, offset in CASES.items():
        packet = "@esi" if typ == 0x9f else "@edi"
        condition = f"wo({packet}) == {typ:x} & poi({packet}+4) > 0 & poi({packet}+4) <= 800"
        command = (f'.if ({condition}) {{ .printf \\"WP188_BODY %x %x\\\\n\\", '
                   f'wo({packet}), poi({packet}+4); db /c 10 poi({packet}+c) L poi({packet}+4); '
                   '.echo WP188_END }; gc')
        commands.append(f'bp byondcore+{offset:x} "{command}"')
    commands.extend([
        r'bp byondcore+4b13d ".printf \"WP188_LIVE %x %x\\n\",poi(@ecx+a74),poi(@ecx+18); gc"',
        r'bp byondcore+4b142 ".printf \"WP188_BOUND %x\\n\",(poi(@esi+a0)!=0); gc"',
        ".echo WP188_READY", "g",
    ])
    return "\n".join(commands) + "\n"


def native_receiver(pid, work, receipts, stack):
    if hashlib.sha256(CORE.read_bytes()).hexdigest() != CORE_SHA:
        raise RuntimeError("the fixture receiver offsets require stock 516.1689")
    script = work / "client-parity.cdb"
    script.write_text(debugger_script(), encoding="ascii")
    symbols = work / "symbols"
    symbols.mkdir()
    env = dict(os.environ, _NT_SYMBOL_PATH=str(symbols), _NT_ALT_SYMBOL_PATH="",
               _NT_DEBUGGER_EXTENSION_PATH="", _NT_SOURCE_PATH="")
    proc = winproc.popen([str(DEBUGGER), "-pd", "-y", str(symbols), "-p", str(pid), "-cf", str(script)],
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
                         text=True, errors="replace", env=env)
    ready = threading.Event()
    errors = receipts["application_errors"] = []
    packets = receipts["application_packets"] = []
    live = receipts["native_particles"] = []

    def consume():
        packet = None
        stage = "begin"
        for line in proc.stdout:
            line = line.strip()
            if line == "WP188_READY":
                ready.set()
            elif m := re.fullmatch(r"WP188_BODY ([0-9a-f]+) ([0-9a-f]+)", line):
                packet = [int(m[1], 16), int(m[2], 16), bytearray()]
            elif packet and (m := re.match(r"^[0-9a-f]{8}\s+((?:[0-9a-f]{2}[- ])+[0-9a-f]{2}|[0-9a-f]{2})(?:\s|$)", line)):
                packet[2].extend(bytes.fromhex(m[1].replace("-", " ")))
            elif line == "WP188_END" and packet:
                typ, size, data = packet
                if size != len(data):
                    errors.append(f"partial application body {typ:x}: {len(data)}/{size}")
                else:
                    marker = re.search(rb"RD_PICTURE ([a-z-]+)", data) if typ == 0xa7 else None
                    if marker:
                        stage = marker[1].decode("ascii")
                    else:
                        packets.append({"stage": stage, "type": typ, "hex": data.hex()})
                packet = None
            elif m := re.fullmatch(r"WP188_LIVE ([0-9a-f]+) ([0-9a-f]+)", line):
                live.append({"stage": stage, "emitter": int(m[1], 16), "active": int(m[2], 16)})
            elif m := re.fullmatch(r"WP188_BOUND ([01])", line):
                live.append({"stage": stage, "attached": bool(int(m[1]))})
            elif any(s in line for s in ("Syntax error", "Couldn't resolve", "Memory access error")):
                errors.append("fixture observation failed: " + line[:120])

    reader = threading.Thread(target=consume, daemon=True)
    reader.start()

    def finish():
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
        reader.join(2)
        proc.stdout.close()

    stack.callback(finish)
    if not ready.wait(7):
        raise RuntimeError("native application observer did not reach its readiness marker")


def compare_application(stock, candidate):
    def packets(receipt):
        return [(p["type"], bytes.fromhex(p["hex"])) for p in receipt["application_packets"]]

    def particles(records):
        updates = [b for t, b in records if t == 8 and b.startswith(b"\x01" + bytes(9) + b"\x01")]
        if len(updates) != 4:
            return None
        if any(b[11:17] != updates[0][11:17] for b in updates):
            return None
        if any(b[17:21] != updates[0][17:21] for b in updates[:3]):
            return None
        if updates[-1][17:21] != b"\xff\xff\0\0":
            return None
        # Local table reference, generation, and emitter number are assigned by each world.
        return [b[:11] + b[21:] for b in updates]

    def look(records, label):
        source = [p for p in records["application_packets"] if p["stage"] == label]
        defs = [bytes.fromhex(p["hex"]) for p in source if p["type"] == 0x26]
        if len(defs) != 1:
            return None
        return defs[0]

    expected, actual = packets(stock), packets(candidate)
    a, b = particles(expected), particles(actual)
    drop_a, drop_b = look(stock, "drop"), look(candidate, "drop")
    color_a, color_b = look(stock, "color"), look(candidate, "color")
    def drop_bind(records, definition):
        binds = [b for t, b in records if t == 8 and b.startswith(b"\x01\0\0\0\0\x01")]
        if not definition or len(binds) != 1 or len(binds[0]) != 22 or binds[0][12:16] != definition[:4]:
            return None
        return binds[0][:6] + binds[0][16:]

    def color_bind(records, definition):
        binds = [b for t, b in records if t == 0x38]
        return bool(definition and binds == [definition[:4] + bytes(8)])

    def files(records):
        return [p for t, p in records if t == 0x9f and p[8:12] == bytes(4)]

    def compiled_data(records):
        offers = {p[:8]: p[22:].split(b"\0", 1)[0] for p in files(records)}
        return {offers[p[:8]].decode("ascii"): p[20:] for t,p in records
                if t == 0x9f and p[8:12] == b"\x01\0\0\0" and offers.get(p[:8]) in (b"page.html", b"note.txt")}

    stable = lambda records, kind: [b for t, b in records if t == kind]
    checks = {"particle_attach_edit_extended_clear": a is not None and a == b,
              "compiled_file_and_sound_offers": len(files(expected)) == 3 and files(expected) == files(actual),
              "clone_show_wire": [(t, b) for t,b in expected if t in (0xb1, 0xb2)]
                                 == [(t, b) for t,b in actual if t in (0xb1, 0xb2)]
                                 and [t for t,b in actual if t in (0xb1, 0xb2)] == [0xb1, 0xb2],
              "clear_winset_dir": all(stable(expected, t) == stable(actual, t) and stable(actual, t)
                                     for t in (0xb4, 0xa8, 0x70)),
              "drop_appearance": bool(drop_a and drop_b and drop_a[4:] == drop_b[4:]),
              "drop_rebind": bool(drop_bind(expected, drop_a) and drop_bind(expected, drop_a) == drop_bind(actual, drop_b)),
              "color_appearance_and_bind": bool(color_a and color_b and color_a[4:] == color_b[4:]
                                                and color_bind(actual, color_b) and color_bind(expected, color_a)),
              "color_view_refresh": stable(expected, 7) == stable(actual, 7) and bool(stable(actual, 7))}
    delivered = compiled_data(actual)
    candidate["compiled_file_data_received"] = sorted(delivered)
    if delivered or not candidate["desktop"]:
        fixture = Path(__file__).with_name("client_parity")
        checks["compiled_file_contents"] = (
            set(delivered) == {"page.html","note.txt"} and
            all(data == (fixture/name).read_bytes() for name,data in delivered.items()))
    return checks


def checks(receipt, snapshots):
    rows = {row["stage"]: row["value"] for row in receipt["values"]}
    if snapshots:
        receipt["application_packets"] = [p for s in snapshots for p in s.get("application_packets", [])]
    result = {
        "local_vars": rows.get("local-vars") == [1, 1, 0, 1, 32, 1],
        "http_while_world_runs": rows.get("http") == ["200 (null)", "hello", 1],
        "http_failure": rows.get("http-failure") == ["0 (null)", 1, 2],
        "loopback_topic": rows.get("world-topic") == "fixture-pong",
        "sound_preloaded": rows.get("preload-return") == 1,
        "observer_complete": not receipt.get("application_errors"),
        "completed": "done" in rows, "frames_received": bool(receipt["frames"]) and not receipt["observer_errors"],
        "processes_exited": receipt["world_exited"] and receipt["client_exited"],
        "world_status": rows.get("status-set") == "fixture status" and rows.get("status-clear") == 1,
    }
    if "native_particles" in receipt:
        live = receipt["native_particles"]
        edits = [e for e in live if "emitter" in e]
        result["native_particle_lifetime"] = (
            [e["attached"] for e in live if "attached" in e] == [True, True, True, False]
            and len(edits) == 3 and len({e["emitter"] for e in edits}) == 1
            and all(e["active"] > 0 for e in edits[1:]))
    if receipt["desktop"]:
        result.update(winset_title=rows.get("title") == "A+B&C=D;E",
                      cloned_window=rows.get("early-clone") == ["MAIN", "false"],
                      later_cloned_window=rows.get("clone-read") == ["MAIN", "false"])
    return result


def main(a):
    work = a.work.resolve()
    class Reply(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/fixture":
                self.send_error(404)
                return
            end = time.monotonic() + 2
            while not (work / "fixture-heartbeat.txt").exists() and time.monotonic() < end:
                time.sleep(.02)
            self.send_response(200)
            self.send_header("Content-Length", "5")
            self.end_headers()
            self.wfile.write(b"hello")

        def log_message(self, *args):
            pass

    with ExitStack() as stack:
        # Hold the refused endpoint without listening so another process cannot occupy it.
        import socket
        refused = stack.enter_context(socket.socket())
        refused.bind(("127.0.0.1", a.port + 3))
        http = stack.enter_context(HTTPServer(("127.0.0.1", a.port + 2), Reply))
        service = threading.Thread(target=http.serve_forever, daemon=True)
        service.start()
        stack.callback(service.join, 2)
        stack.callback(http.shutdown)

        def attach(pid, directory, receipt):
            if a.native_bytes:
                if a.headless or a.dmb.stem != "client_parity":
                    raise ValueError("native receiver requires the hidden client_parity miniature")
                truth = directory / "feature_values.ndjson"
                end = time.monotonic() + 12
                while not truth.is_file() and winproc.alive(pid) and time.monotonic() < end:
                    time.sleep(.05)
                if not truth.is_file() or json.loads(truth.read_bytes().splitlines()[0])["stage"] != "begin":
                    raise RuntimeError("fixture did not reach its first application marker")
                native_receiver(pid, directory, receipt, stack)
            (directory / "fixture-observer.ready").touch()

        if a.headless:
            os.environ["RUSTYOND_CLIENT_PARITY_FIXTURE"] = "1"
        def evaluate(receipt, snapshots):
            result = checks(receipt, snapshots)
            if a.stock_reference:
                stock = json.loads(a.stock_reference.read_bytes())
                result["same_fixture"] = stock["dmb_sha256"] == receipt["dmb_sha256"]
                result.update(compare_application(stock, receipt))
            return result

        return run(a, actions_text="idle 230\n", evaluate=evaluate, after_launch=attach)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("dmb", "work", "out"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--server", type=Path)
    parser.add_argument("--headless", type=Path)
    parser.add_argument("--stock-reference", type=Path)
    parser.add_argument("--native-bytes", action="store_true")
    parser.set_defaults(preload=0, offer=None)
    sys.exit(main(parser.parse_args()))
