"""Reconstruct the drawextent fixture's held objects and remote turfs at each mark.

Pass one headless load-client --sequence/--bodies recording to inspect it, or
pass stock then candidate to compare. The same walk.txt must drive both runs.
"""
import argparse
import json
import struct
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tools" / "vc"))
from clientdiff.wire import R


def apply_objects(reader, objects):
    flags = reader.u8()
    if flags & 2:
        reader.u16()
    if flags & 4:
        reader.u16()
    for array in range(10):
        if reader.empty():
            break
        for _ in range(reader.u8()):
            ref = reader.u32()
            key = reader.u16()
            if ref not in objects or key != objects[ref][0]:
                objects[ref] = [key, None, None]
            if array == 0:
                objects[ref][1] = None
            elif array == 1:
                x, y, z = struct.unpack("<HHH", reader.take(6))
                objects[ref][1] = None if 65535 in (x, y) else (x, y, z)
            elif array == 4:
                objects[ref][2] = reader.u32()
            elif array == 8:
                reader.take(5 * reader.u16())
            else:
                reader.take({2: 4, 3: 1, 5: 8, 6: 8, 7: 8, 9: 4}[array])
    if any(reader.take(reader.left())):
        raise ValueError("unread object records")


def turf_position(r):
    if r.u8() != 0:
        raise ValueError("unexpected remote-turf coordinate encoding")
    return ",".join(str(r.u16() + 1) for _ in range(3))


def grid_count(r, count=None):
    """Skip exactly one map RLE column, including DD's implicit first 0xffff."""
    seen = 0
    while not r.empty() and (count is None or seen < count):
        value = r.u32()
        seen += (r.u8() + (2 if seen == 0 else 1)) if value == 0xffffffff else 1
    if count is not None and seen != count:
        raise ValueError("map run exceeds refresh footprint")
    return seen


def observe(path):
    appearances, objects, remote, areas, snapshots = {}, {}, {}, {}, {}
    area_looks = {}
    pending_cells = 0
    puts, bindings, withdrawals, acknowledgements = set(), set(), set(), set()
    stage = None

    def finish():
        if not stage:
            return
        if stage not in acknowledgements or remote.keys() != areas.keys():
            raise ValueError(f"incomplete stage {stage}: server acknowledgement or area missing")
        held = sorted(appearances[look] for _, pos, look in objects.values()
                      if pos is not None and appearances.get(look, "").startswith("extent-"))
        looks = {pos: [appearances.get(look, f"undefined turf look {look}"),
                       appearances.get(area_looks.get(areas[pos]), f"undefined area {areas[pos]}")]
                 for pos, look in sorted(remote.items())}
        snapshots[stage] = dict(held=held, remote=looks, puts=sorted(puts),
                                bindings=sorted(bindings), withdrawals=sorted(withdrawals))

    for line in path.open(encoding="utf-8"):
        row = json.loads(line)
        event = row.get("event")
        if event == "mark":
            finish()
            stage = row["detail"]
            puts.clear()
            bindings.clear()
            withdrawals.clear()
        elif event == "server-mark":
            fields = row["detail"].split()
            if len(fields) >= 2 and fields[0] == "RD_MARK":
                acknowledgements.add(fields[1])
        elif event == "mark-timeout":
            raise ValueError(f"load-client timed out at {row['detail']}")
        if row.get("dir") != "s2c":
            continue
        typ = int(row["type"], 16)
        if typ not in (0x26, 0x08, 0x14, 0x20, 0x61, 0x6f, 0xc9, 0xca, 0xcb):
            continue
        r = R(bytes.fromhex(row["hex"]))
        if typ == 0x26:
            look = r.u32()
            appearances[look] = r.cstr()
        elif typ == 0x08:
            apply_objects(r, objects)
        elif typ in (0x14, 0x61):
            r.take(6)
            pending_cells = grid_count(r)
        elif typ == 0x20:
            grid_count(r, pending_cells)
            pending_cells = 0
            for _ in range(r.u16()):
                index = r.u32()
                area_looks[index] = r.u32()
            if not r.empty():
                raise ValueError("unread area bindings")
        elif typ == 0x6f:
            while not r.empty():
                objects.pop(r.u32(), None)
        elif typ == 0xc9:
            if r.u8():
                raise ValueError("unexpected removal header")
            for _ in range(r.u16()):
                pos = turf_position(r)
                withdrawals.add(pos)
                remote.pop(pos, None)
                areas.pop(pos, None)
            if not r.empty():
                raise ValueError("unread removal records")
        else:
            while not r.empty():
                pos = turf_position(r)
                value = r.u32()
                if typ == 0xca:
                    if value not in (0, 65535) and value not in appearances:
                        raise ValueError(f"undeclared remote turf appearance {value}")
                    puts.add(pos)
                    remote[pos] = value
                else:
                    bindings.add(pos)
                    areas[pos] = value
    finish()
    expected = ["setup", "near", "far", "return", "shrink", "grow", "remove-one", "remove"]
    if list(snapshots) != expected:
        raise ValueError(f"expected {expected}, got {list(snapshots)}")
    return snapshots


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock", type=Path)
    parser.add_argument("candidate", type=Path, nargs="?")
    args = parser.parse_args()
    stock = observe(args.stock)
    expected_markers = {"30,12,1": ["shared turf", "shared area"],
                        "31,12,1": ["threshold turf", "threshold area"]}
    if not stock["setup"]["held"] or any(stock["setup"]["remote"].get(pos) != pair
                                         for pos, pair in expected_markers.items()):
        raise ValueError("stock setup did not publish the witness objects and both named turf/area pairs")
    if not args.candidate:
        print(json.dumps(stock, indent=2))
        return 0
    candidate = observe(args.candidate)
    failed = False
    for stage, expected in stock.items():
        for field, value in expected.items():
            actual = candidate[stage][field]
            if actual != value:
                print(f"{stage} {field}: stock={value} candidate={actual}")
                failed = True
    print(f"{len(stock)} stages, {'FAIL' if failed else 'PASS'}")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
