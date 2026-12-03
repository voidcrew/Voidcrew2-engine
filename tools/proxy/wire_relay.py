"""Transparent BYOND wire relay with raw-frame logging.

Usage: python wire_relay.py <listen_port> <target_port> <log_path> [--metadata-only]

Use --metadata-only to record just direction, frame type and wire length.

Accepts any number of connections until stopped. Each connection that sends
data gets its own log: the first one writes <log_path>, later ones
<log_path>.2, <log_path>.3, ... A connection that closes without sending
anything (a port probe) writes no log and takes no number.
"""

import argparse
import ipaddress
import os
import socket
import struct
import threading

args = argparse.ArgumentParser(description=__doc__)
args.add_argument("listen_port", type=int)
args.add_argument("target_port", type=int)
args.add_argument("log_path")
args.add_argument("--metadata-only", action="store_true")
args.add_argument("--address", default="127.0.0.1", help="local IPv4 address of both relay and server")
options = args.parse_args()
try:
    address = ipaddress.IPv4Address(options.address)
except ipaddress.AddressValueError as exc:
    args.error(str(exc))
if not address.is_loopback:
    private_networks = ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")
    if not any(address in ipaddress.IPv4Network(net) for net in private_networks):
        args.error("--address must be loopback or a private LAN address")
    if not options.metadata_only:
        args.error("LAN observation requires --metadata-only")

listen_port = options.listen_port
target_port = options.target_port
log_path = options.log_path


class FrameParser:
    def __init__(self):
        self.buf = bytearray()
        self.sequenced = False

    def feed(self, chunk):
        self.buf.extend(chunk)
        out = []
        while True:
            frame = self.next()
            if frame is None:
                break
            out.append(frame)
        return out

    def next(self):
        data = self.buf
        off = 2 if self.sequenced else 0
        need = off + 4
        if len(data) < need:
            return None
        seq = struct.unpack_from(">H", data, 0)[0] if self.sequenced else None
        typ, ln = struct.unpack_from(">HH", data, off)
        hdr = 4
        if typ == 0x00A0 and ln == 6:
            if len(data) < off + 10:
                return None
            typ, ln = struct.unpack_from(">HI", data, off + 4)
            hdr = 10
        end = off + hdr + ln
        if len(data) < end:
            return None
        payload = bytes(data[off + hdr : end])
        del data[:end]
        return seq, typ, payload


numbering = threading.Lock()
next_number = [1]


class Connection:
    """One client <-> server pair; its log opens on the first byte."""

    def __init__(self, client):
        self.client = client
        self.server = socket.create_connection((options.address, target_port))
        self.lock = threading.Lock()
        self.file = None
        self.c2s = FrameParser()
        self.s2c = FrameParser()

    def log(self, line):
        with self.lock:
            if self.file is None:
                with numbering:
                    n = next_number[0]
                    next_number[0] += 1
                path = log_path if n == 1 else f"{log_path}.{n}"
                self.file = open(path, "w", encoding="utf-8", buffering=1)
                print(f"connection {n} -> {path}", flush=True)
            self.file.write(line + "\n")

    def pump(self, src, dst, parser, direction):
        try:
            while True:
                chunk = src.recv(65536)
                if not chunk:
                    break
                for seq, typ, payload in parser.feed(chunk):
                    if options.metadata_only:
                        self.log(f"{direction} type=0x{typ:04x} len={len(payload)}")
                    else:
                        tag = "" if seq is None else f" seq={seq:04x}"
                        self.log(f"{direction}{tag} type=0x{typ:04x} len={len(payload)} {payload.hex(' ')}")
                    # Only c2s frames carry the 2-byte sequence prefix, from the
                    # server's 0x0001 reply on; s2c frames stay unsequenced.
                    if direction == "s2c" and typ == 0x0001:
                        self.c2s.sequenced = True
                dst.sendall(chunk)
        except Exception as exc:
            if self.file is not None:
                self.log(f"{direction} error: {exc}")
        finally:
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    def run(self):
        threads = [
            threading.Thread(target=self.pump, args=(self.client, self.server, self.c2s, "c2s"), daemon=True),
            threading.Thread(target=self.pump, args=(self.server, self.client, self.s2c, "s2c"), daemon=True),
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        self.client.close()
        self.server.close()
        if self.file is not None:
            self.file.close()


if os.path.dirname(log_path):
    os.makedirs(os.path.dirname(log_path), exist_ok=True)

relay = socket.socket()
if os.name == "nt":
    relay.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
else:
    relay.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
relay.bind((options.address, listen_port))
relay.listen(8)
print(f"relay listening {options.address}:{listen_port} -> {options.address}:{target_port}", flush=True)

while True:
    client, caddr = relay.accept()
    try:
        conn = Connection(client)
    except OSError as exc:
        print(f"client {caddr}: server unreachable: {exc}", flush=True)
        client.close()
        continue
    threading.Thread(target=conn.run, daemon=True).start()
