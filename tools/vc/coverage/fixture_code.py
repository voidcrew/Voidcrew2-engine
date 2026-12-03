"""Read cached 516 probe code only when the corresponding fixture inputs match this checkout."""
import re
import struct

from catalog import ROOT
from dmb_rewrite import Rd, Ver, parse_header, read_class
from dmb_opcodes import load_opcodes, walk


def proc_words(data):
    base,gen,lhs,rhs,flags,_,body,_ = parse_header(data)
    if gen != 516:
        raise ValueError(f"GEN {gen}")
    wide = bool(flags & 0x40000000)
    r = Rd(data,body,wide)
    v = Ver(gen,lhs,rhs,wide)
    total = r.u16()*r.u16()*r.u16()
    while total > 0:
        r.take(12 if wide else 6)
        run = r.u8()
        if not run:
            raise ValueError("empty map run")
        total -= run
    r.take(4)
    for _ in range(r.id()):
        read_class(r,v)
    for _ in range(r.id()):
        r.id()
        r.id()
        if r.u8() & 0x80:
            r.take(6)
    strings = []
    for _ in range(r.id()):
        length = 0
        while True:
            n = r.u16() ^ ((r.p-2-base)&0xffff)
            length += n
            if n != 0xffff:
                break
        key = r.p-base
        strings.append(bytes(b^((key+9*i)&255) for i,b in enumerate(r.take(length))).decode("latin1"))
    r.take(4)
    lists = []
    for _ in range(r.id()):
        n = r.u16()
        lists.append(struct.unpack(f"<{n}{'I' if wide else 'H'}",r.take(n*(4 if wide else 2))))
    for _ in range(r.id()):
        path = r.id()
        r.take((12 if wide else 6)+2)
        if r.u8()>=0x80:
            r.take(5)
        code = r.id()
        r.id()
        r.id()
        if code<len(lists) and path<len(strings):
            yield strings[path],lists[code],strings


def inputs(dme,root):
    pending = [dme]
    found = set()
    while pending:
        file = pending.pop()
        if file in found:
            continue
        if not file.is_relative_to(root) or not file.is_file():
            raise ValueError("missing or external include")
        found.add(file)
        if file.suffix not in (".dm",".dme"):
            continue
        for name in re.findall(r'(?im)^\s*#include\s+"([^"]+)"',file.read_text(encoding="utf-8-sig",errors="replace")):
            pending.append((file.parent/name.replace("\\","/")).resolve())
    return found


def index_fixtures(cat,cache):
    table = load_opcodes()
    root = ROOT/"tests/probes_diff"
    used,skipped = [],[]
    for dme in sorted(root.glob("*/*.dme")):
        rel = dme.relative_to(root)
        dmb = (cache/rel).with_suffix(".dmb")
        if not dmb.is_file():
            continue
        try:
            files = inputs(dme,root)
            declarations = {}
            for file in sorted(files):
                other = cache/file.relative_to(root)
                if other.read_bytes()!=file.read_bytes() or other.stat().st_mtime_ns>dmb.stat().st_mtime_ns+2_000_000_000:
                    raise ValueError("changed fixture inputs")
                if file.suffix not in (".dme",".dm"):
                    continue
                for i,line in enumerate(file.read_text(encoding="utf-8-sig",errors="replace").splitlines(),1):
                    m = re.match(r"\s*/?(?:proc/)?(t\d+)\s*\(",line,re.I)
                    if m:
                        declarations[m[1].lower()] = (file.relative_to(ROOT).as_posix(),i)
            pending = []
            for proc,words,_ in proc_words(dmb.read_bytes()):
                method = proc.lower().removeprefix("/proc/")
                if method not in declarations:
                    continue
                location,line = declarations[method]
                exercised = set()
                for op,known in walk(words,table):
                    if not known:
                        raise ValueError(f"unknown instruction {op:x}")
                    exercised.add(op)
                pending.extend((op,location,line) for op in exercised)
            for op,location,line in pending:
                cat[f"opcode:{op:04x}"].test(location,line,"diff bytecode")
            if pending:
                used.append(rel.as_posix())
        except (ValueError,IndexError,struct.error,SystemExit,OSError) as error:
            skipped.append(f"{rel.as_posix()} ({error})")
    return used,skipped
