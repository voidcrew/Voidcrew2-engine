"""Resolve a native_sample TSV to a dictionary keyed by sampled address.

python native_symbols.py stacks.tsv byond-dmb.exe symbols.json --symbolizer llvm-symbolizer
Keep the matching MSVC PDB beside the executable. Only local symbols are used.
"""
import argparse
import json
from pathlib import Path
import struct
import subprocess


def image_base(exe):
    with exe.open("rb") as f:
        f.seek(60)
        pe = struct.unpack("<I", f.read(4))[0]
        f.seek(pe)
        if f.read(4) != b"PE\0\0":
            raise ValueError("expected a PE executable")
        f.seek(pe + 24)
        if f.read(2) != b"\x0b\x02":
            raise ValueError("expected a PE32+ executable")
        f.seek(pe + 48)
        return struct.unpack("<Q", f.read(8))[0]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("samples", type=Path)
    parser.add_argument("exe", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--symbolizer", default="llvm-symbolizer")
    args = parser.parse_args()
    modules = []
    pcs = set()
    with args.samples.open(encoding="utf-8", errors="replace") as f:
        for line in f:
            kind, *fields = line.rstrip("\n").split("\t")
            if kind == "M":
                modules.append((int(fields[0], 16), int(fields[1], 16), Path(fields[2])))
            elif kind == "S":
                pcs.add(int(fields[2], 16))
                # A saved return PC points just past the call instruction.
                pcs.update(int(ip, 16) - 1 for ip in fields[3:])
    symbols = {}
    engine = []
    base = image_base(args.exe)
    for pc in sorted(pcs):
        for start, size, path in modules:
            if start <= pc < start + size:
                rva = pc - start
                symbols[pc] = [[f"{path.name}+0x{rva:x}", ""]]
                if path.name.lower() == args.exe.name.lower():
                    engine.append((pc, base + rva))
                break
        else:
            symbols[pc] = [["unknown module", ""]]
    if not engine:
        raise ValueError("no samples in the specified executable")
    cmd = [args.symbolizer, "--use-native-pdb-reader", "--inlines", f"--obj={args.exe.resolve()}"]
    resolved = subprocess.run(cmd, input="".join(f"{addr:#x}\n" for _, addr in engine),
                              capture_output=True, text=True, errors="replace", check=True)
    blocks = resolved.stdout.strip().split("\n\n")
    if len(blocks) != len(engine) or not any(".rs:" in block for block in blocks):
        raise ValueError(f"could not resolve engine symbols: {resolved.stderr}")
    for (pc, _), block in zip(engine, blocks):
        rows = block.splitlines()
        if len(rows) % 2:
            raise ValueError(f"malformed llvm-symbolizer output: {rows}")
        symbols[pc] = list(zip(rows[::2], rows[1::2]))
    args.output.write_text(json.dumps({f"{pc:x}": v for pc, v in symbols.items()}), encoding="utf-8")


if __name__ == "__main__":
    main()
