"""Compare complete connection egress, pass boundaries, and link caches.

Use two RUSTYOND_MAP_CAPTURE directories or two fixture JSON recordings.
The external replayer must start from the same scene and connection keys.
"""
import argparse
from collections import defaultdict
from dataclasses import dataclass, field
import json
from pathlib import Path
import struct


@dataclass
class Stream:
    data: bytes
    passes: list = field(default_factory=list)


def load(path):
    if path.is_file():
        data = defaultdict(bytearray)
        marks = defaultdict(list)
        for row in json.loads(path.read_text(encoding="utf-8")):
            link = row["connection"]
            data[link].extend(bytes.fromhex(row["bytes"]))
            marks[link].append((row["pass"], len(data[link]), row["cache"]))
        if not data:
            raise ValueError(f"no connection streams in {path}")
        return {k: Stream(bytes(v), marks[k]) for k, v in data.items()}

    result = {}
    for wire in path.glob("link-*.s2c"):
        link = int(wire.stem.removeprefix("link-"))
        stream = Stream(wire.read_bytes())
        previous = 0
        for line in wire.with_suffix(".jsonl").read_text(encoding="utf-8").splitlines():
            row = json.loads(line)
            pos = row["offset"]
            if not previous <= pos <= len(stream.data):
                raise ValueError(f"bad capture offset {pos} on link {link}")
            previous = pos
            if "cache" in row["data"]:
                mark = (row["event"], row["data"]["tick"], row["data"]["time"])
                stream.passes.append((mark, pos, row["data"]["cache"]))
        result[link] = stream
    if not result:
        raise ValueError(f"no connection streams in {path}")
    return result


def frame_at(data, offset):
    pos = 0
    while pos < len(data):
        if len(data) - pos < 4:
            return f"incomplete header at {pos}"
        typ, size = struct.unpack_from(">HH", data, pos)
        body = pos + 4
        if typ == 0xA0 and size >= 6:
            if len(data) - body < 6:
                return f"incomplete extended header at {pos}"
            typ, size = struct.unpack_from(">HI", data, body)
            body += 6
        if body + size > len(data):
            return f"0x{typ:04x} (truncated at {len(data)})"
        if offset < body + size:
            return f"0x{typ:04x}"
        pos = body + size
    return "end"


def compare(reference, candidate):
    if reference.keys() != candidate.keys():
        raise ValueError(f"different connection IDs {sorted(reference)} vs {sorted(candidate)}")
    for link in sorted(reference):
        left, right = reference[link], candidate[link]
        pos = 0
        for i in range(max(len(left.passes), len(right.passes)) + 1):
            def boundary(stream):
                if i < len(stream.passes):
                    return stream.passes[i]
                return ("end", len(stream.data), None)

            a, b = boundary(left), boundary(right)
            x, y = left.data[pos:a[1]], right.data[pos:b[1]]
            if (a[0], x) != (b[0], y):
                where = pos + next((j for j, (v, w) in enumerate(zip(x, y)) if v != w),
                                   min(len(x), len(y)))
                raise ValueError(f"connection {link}, pass {i} {a[0]} / {b[0]}, byte {where}, "
                                 f"frame {frame_at(left.data, where)} / {frame_at(right.data, where)}")
            if a[2] != b[2]:
                raise ValueError(f"connection {link}, pass {i} {a[0]}, cache differs at byte {a[1]}")
            pos = a[1]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    try:
        reference, candidate = load(args.reference), load(args.candidate)
        compare(reference, candidate)
    except (ValueError, OSError, struct.error) as error:
        parser.exit(1, f"{error}\n")
    print(f"Matched {len(reference)} connections, {sum(len(s.data) for s in reference.values())} bytes "
          f"and {sum(len(s.passes) for s in reference.values())} publication checkpoints.")
