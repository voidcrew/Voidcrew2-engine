"""Run a previously compiled small world in isolation. Run under the probe gate."""
import argparse
import json
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/scripts"))
import winproc


def stop(child):
    if child and child.poll() is None:
        child.kill()
    if child:
        child.wait(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--starts", type=int, choices=(1, 2, 3), default=1)
    parser.add_argument("--stock", action="store_true")
    parser.add_argument("--check-port", action="store_true", help="verify the old and new TCP endpoints")
    parser.add_argument("--client", type=Path)
    parser.add_argument("--dmb", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--expect", type=Path, help="compare events against a saved stock trace")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    server_exe = args.server.resolve()
    dmb = args.dmb.resolve()
    args.scratch.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.scratch) as folder:
        wd = Path(folder)
        shutil.copy(dmb, wd)
        if dmb.with_suffix(".rsc").exists():
            shutil.copy(dmb.with_suffix(".rsc"), wd)
        addr = f"127.0.0.1:{args.port}"
        cmd = [server_exe, dmb.name]
        if args.stock:
            cmd += [str(args.port), "-ports", f"{args.port}-{args.port+1}", "-ip", "127.0.0.1",
                    "-trusted", "-invisible", "-nowebclient", "-close"]
        else:
            cmd += ["--auto", "--quiet", "--boot", "--listen", addr, "-ports", f"{args.port}-{args.port+1}", "--boot-wall-limit", "28", "--boot-max-rss-mib", "896"]
        cmd += ["-params", f"player={1 if args.client else ''}&testport={args.port+1}"]
        trace = wd / "trace.txt"
        config_files = {}
        receipt_paths = []
        for launch in range(args.starts):
            deadline = time.monotonic() + 30
            with args.out.with_suffix(f".{launch}.server.log").open("wb") as log, args.out.with_suffix(f".{launch}.client.log").open("wb") as clog:
                client = None
                server = winproc.popen(cmd, cwd=wd, stdout=log, stderr=subprocess.STDOUT)
                try:
                    while time.monotonic() < deadline and server.poll() is None:
                        if args.check_port and trace.exists() and "switch " in trace.read_text() and not (wd / "contact.txt").exists():
                            def listening(port):
                                try:
                                    with socket.create_connection(("127.0.0.1", port), timeout=.25):
                                        return True
                                except OSError:
                                    return False
                            (wd / "contact.txt").write_text(f"tcp {int(listening(args.port))} {int(listening(args.port+1))}")
                        if args.client and client is None and trace.exists():
                            # A boot trace can precede the Rust socket bind. Wait for the
                            # actual listener without consuming the fixture's one player.
                            try:
                                with socket.create_connection(("127.0.0.1", args.port), timeout=.2):
                                    pass
                            except OSError:
                                time.sleep(.05)
                                continue
                            script = wd / "idle.txt"
                            script.write_text("idle 20\n", encoding="ascii")
                            client = winproc.popen([args.client.resolve(), "load-client", "--connect", addr,
                                                    "--clients", "1", "--duration", "24", "--script", script],
                                                   cwd=wd, stdout=clog, stderr=subprocess.STDOUT)
                        time.sleep(.05)
                finally:
                    exited = server.poll()
                    stop(client)
                    stop(server)
            if exited != 0:
                break
            if launch == 0 and args.starts > 1:
                # The first process wrote only fixture records to this isolated cfg.
                config_files = {p.relative_to(wd).as_posix(): p.read_text(errors="replace")
                                for p in sorted((wd / "cfg").rglob("*.txt"))}
                receipt_paths = [p.relative_to(wd).as_posix() for p in sorted(wd.rglob("*"))
                                 if p.is_file() and p.suffix not in (".dmb", ".rsc")]
        lines = trace.read_text(encoding="utf-8").splitlines() if trace.exists() else []
        receipt = {"trace": lines, "exit": exited}
        if args.starts > 1:
            receipt["config_files"] = config_files
            receipt["files_after_first_exit"] = receipt_paths
        args.out.write_text(json.dumps(receipt, indent=2), encoding="utf-8")
        print(f"{dmb.stem} {'stock' if args.stock else 'candidate'}: {len(lines)} events, exit={exited}")
        if args.expect:
            def normalize(events):
                identities = [row.split()[2:] for row in events if row.startswith("client ")]
                if identities and any(identity != identities[0] for identity in identities):
                    raise ValueError("player identity changed between rounds")
                return [" ".join(row.split()[:2]) if row.startswith("client ") else row for row in events]
            expected = json.loads(args.expect.read_text(encoding="utf-8"))
            wanted = normalize(expected["trace"])
            if args.client and not any(row.startswith("client ") for row in wanted):
                # A playerless stock trace verifies world order. Independently
                # require the same headless player to enter each new round once.
                with_player = []
                for row in wanted:
                    with_player.append(row)
                    if row.startswith("new "):
                        with_player.append("client " + row.split()[1])
                wanted = with_player
                if any(len(row.split()) != 4 for row in lines if row.startswith("client ")):
                    raise ValueError("missing client key or computer_id")
            if normalize(lines) != wanted or exited != expected["exit"]:
                print("trace differs from stock")
                return 1
        return 0 if exited == 0 and lines else 1


if __name__ == "__main__":
    sys.exit(main())
