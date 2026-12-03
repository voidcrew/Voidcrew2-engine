"""Prepare paired opcode timings from the ice load histogram.

Run from an empty output directory. Generate the DM with 'source', compile
opcost.dme, then use 'pack work.json' to fill the straight-line kernels.
Run opcode-cost.dmb once on each engine and pass both opcost-rows.txt files
to 'compare'. Clock deltas include dispatch. Each setup and teardown runs
outside the timed interval. A nonpositive control-adjusted value is unresolved.
"""
import argparse
import json
from pathlib import Path
import re
import struct
import sys

ENGINE = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ENGINE / "tools/scripts"))
from dmb_opcodes import load_opcodes
from dmb_rewrite import Rd, Ver, parse_header, read_class

WIDTH = 64
REPS = 2048
SLOTS = 10
LOCAL, ARG, SET_CACHE = 0xffda, 0xffd9, 0xffdc


def source():
    sections = [f"""world
    fps = 20
    maxx = 1
    maxy = 1
    maxz = 1

/datum/receiver
    var/value = 3

/world/New()
    ..()
    spawn(1)
        measure()
        shutdown()

/proc/measure()
    var/datum/receiver/receiver = new
    var/list/items = list("key" = 1)
    items.len = {WIDTH}
    for(var/k in 1 to {WIDTH})
        items[k] = k
    var/control
    var/subject
"""]
    for i in range(SLOTS):
        sections.append(f"""    control = 0
    subject = 0
    for(var/j{i} in 1 to {REPS})
        control += control_{i}(receiver, items)
        subject += subject_{i}(receiver, items)
    text2file("OPCOST row={i} n={WIDTH*REPS} control_us=[control*world.tick_lag*1000] subject_us=[subject*world.tick_lag*1000]", "opcost-rows.txt")
    sleep(1)
""")
    for i in range(SLOTS):
        for side, kind in enumerate(("control", "subject")):
            marker = 9000 + 4*i + 2*side
            sections.append(f"""
/proc/{kind}_{i}(datum/receiver/receiver, list/items)
    var/scratch = {marker}
    var/start = world.tick_usage
    scratch = {marker+1}
    return world.tick_usage - start + 0 * scratch
""")
    Path("opcost.dme").write_text("".join(sections), encoding="ascii")


def tables(data):
    """Read the string ids, list byte ranges and proc-to-list mapping for this fixture."""
    base, gen, lhs, rhs, flags, _, start, _ = parse_header(data)
    version = Ver(gen, lhs, rhs, bool(flags & 0x40000000))
    reader = Rd(data, start, version.large)
    cells = reader.u16() * reader.u16() * reader.u16()
    while cells:
        for _ in range(3):
            reader.id()
        cells -= reader.u8()
    reader.u32()
    for _ in range(reader.id()):
        read_class(reader, version)
    for _ in range(reader.id()):
        reader.id()
        reader.id()
        if reader.u8() & 0x80:
            reader.take(6)
    strings = []
    for _ in range(reader.id()):
        length = 0
        while True:
            key = (reader.p - base) & 65535
            part = reader.u16() ^ key
            length += part
            if part != 65535:
                break
        key = (reader.p - base) & 255
        decoded = bytes(b ^ ((key + 9*i) & 255) for i, b in enumerate(reader.take(length)))
        strings.append(decoded.decode("latin1"))
    reader.u32()  # string CRC
    rows = []
    for _ in range(reader.id()):
        start = reader.p
        words = [reader.id() for _ in range(reader.u16())]
        rows.append((start, reader.p, words))
    procs = {}
    for _ in range(reader.id()):
        path = strings[reader.id()]
        for _ in range(3):
            reader.id()
        reader.take(2)
        if reader.u8() >= 0x80:
            reader.take(5)
        procs[path] = reader.id()
        reader.id()
        reader.id()
    return ("I" if version.large else "H"), strings, rows, procs


def rank(path):
    samples = [r for r in json.loads(path.read_text()) if r["planet"] == "ice_deep"]
    at = {r["label"]: json.loads(r["work"]) for r in samples}
    start, end = at["load.begin"], at["load.end"]
    counts = [b-a for a, b in zip(start["by_opcode"], end["by_opcode"], strict=True)]
    assert sum(counts) == end["counts"]["opcodes"] - start["counts"]["opcodes"]
    names = load_opcodes()
    return [(op, names[op][0], counts[op]) for op in sorted(range(len(counts)), key=counts.__getitem__, reverse=True)[:SLOTS]]


def block(op, strings, scratch, offset):
    """Return untimed stack setup, timed instructions and the operand case."""
    integer = [0x50, 1]
    if op == 0x33:
        return [], [op, SET_CACHE, ARG, 0, strings.index("value")] * WIDTH, "declared receiver field"
    if op == 0x34:
        return integer * WIDTH, [op, LOCAL, scratch] * WIDTH, "numeric local write"
    if op == 0x50:
        return [], integer * WIDTH, "positive integer"
    if op == 0x60:
        return [], [op, 6, strings.index("key")] * WIDTH, "interned text"
    if op == 0x0d:
        return integer * WIDTH, [op] * WIDTH, "nonzero number"
    if op == 0x0e:
        return integer, [op] * WIDTH, "alternating numeric booleans"
    if op == 0x53:
        return [0x33, ARG, 1, 0x52, 5, 0], [op] * WIDTH, "successful list iteration"
    if op == 0x85:
        return [], [op, 17] * WIDTH, "source line 17"
    if op in (0x11, 0xb2):
        setup = integer if op == 0xb2 else []
        body = []
        for _ in range(WIDTH):
            body.extend([op, offset + len(body) + 2])
        return setup, body, "next-instruction target"
    raise ValueError(f"no kernel for opcode {op:#x}")


def marker_at(words, marker):
    signature = [0x50, marker, 0x34, LOCAL]
    hits = [i for i in range(len(words)-4) if words[i:i+4] == signature]
    if len(hits) != 1:
        raise ValueError(f"expected one compiled scratch assignment to {marker}, got {hits}")
    return hits[0]


def pack(work):
    ranks = rank(work)
    original = Path("opcost.dmb").read_bytes()
    fmt, strings, rows, procs = tables(original)
    edits = {}
    manifest = []
    for i, (op, name, hits) in enumerate(ranks):
        for side, kind in enumerate(("control", "subject")):
            index = procs[f"/proc/{kind}_{i}"]
            lo, hi, words = rows[index]
            marker = 9000 + 4*i + 2*side
            first, last = marker_at(words, marker), marker_at(words, marker+1)
            scratch = words[first+4]
            assert first+5 <= last and words[last+4] == scratch
            setup, _, _ = block(op, strings, scratch, 0)
            # Replacing the first five-word store changes the PC of the second.
            _, body, case = block(op, strings, scratch, last + len(setup)-5)
            tail = words[last+5:]
            tick_usage = strings.index("tick_usage")
            # DM can reuse the world receiver from the first clock read. A GetVar
            # kernel changes that receiver, so qualify the ending clock on both sides.
            clock = [0x33, SET_CACHE, 0xffe5, tick_usage]
            if tail[:2] == [0x33, tick_usage]:
                tail = clock + tail[2:]
            assert tail[:4] == clock
            replacement = words[:first] + setup + words[first+5:last] + (body if side else []) + tail
            assert index not in edits and len(replacement) < 65536
            edits[index] = (lo, hi, replacement)
        manifest.append(dict(op=op, name=name, ice_count=hits, kernel=case))
    out = bytearray(original)
    for lo, hi, words in sorted(edits.values(), reverse=True):
        out[lo:hi] = struct.pack("<H", len(words)) + struct.pack(f"<{len(words)}{fmt}", *words)
    check_fmt, check_strings, check_rows, check_procs = tables(out)
    assert (fmt, strings, procs) == (check_fmt, check_strings, check_procs)
    for i, (_, _, words) in enumerate(check_rows):
        assert words == (edits[i][2] if i in edits else rows[i][2])
    Path("opcode-cost.dmb").write_bytes(out)
    if Path("opcost.rsc").exists():
        Path("opcode-cost.rsc").write_bytes(Path("opcost.rsc").read_bytes())
    Path("ranks.json").write_text(json.dumps(manifest, indent=2))


def timings(path):
    values = {}
    pattern = r"OPCOST row=(\d+) n=(\d+) control_us=([\d.eE+-]+) subject_us=([\d.eE+-]+)"
    for row, count, control, subject in re.findall(pattern, path.read_text()):
        i = int(row)
        assert i not in values and int(count) == REPS * WIDTH
        values[i] = (float(subject) - float(control)) * 1000 / int(count)
    assert set(values) == set(range(SLOTS)), "missing OPCOST rows"
    return values


def compare(stock, engine):
    ranks = json.loads(Path("ranks.json").read_text())
    dd, rd = timings(stock), timings(engine)
    for i, row in enumerate(ranks):
        ratio = rd[i] / dd[i] if min(rd[i], dd[i]) > 0 else None
        print(json.dumps(dict(**row, dd_ns=dd[i], rustdream_ns=rd[i], ratio=ratio,
                              over_2x=ratio > 2 if ratio is not None else None)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="mode", required=True)
    commands.add_parser("source")
    commands.add_parser("pack").add_argument("work", type=Path)
    report = commands.add_parser("compare")
    report.add_argument("stock", type=Path)
    report.add_argument("engine", type=Path)
    args = parser.parse_args()
    if args.mode == "source":
        source()
    elif args.mode == "pack":
        pack(args.work)
    else:
        compare(args.stock, args.engine)
