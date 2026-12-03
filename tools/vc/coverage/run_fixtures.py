"""Run bulk differential coverage fixtures against stock DreamDaemon and RustDream.

Executes coverage fixture packs (tests/probes_diff/cov_* and tests/probes_diff/_coverage/*)
in an isolated temporary directory so no generated binaries or raw DreamDaemon banners touch
the git worktree. Records per-check PASS/FAIL verdicts mapped to matrix row ids via
`// @cov <row_id> ...` annotations above each check proc.
"""
import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[3]
CREATE_NO_WINDOW = 0x08000000
DEFAULT_BYOND_BIN = Path(os.environ.get("BYOND_BIN", r"C:\Program Files (x86)\BYOND\bin"))


def find_probes(selected=None):
    probes = []
    root = ROOT / "tests/probes_diff"
    for d in sorted(root.glob("cov_*")):
        if d.is_dir() and (d / f"{d.name}.dme").is_file():
            probes.append((d.name, d, "regression"))
    cov_dir = root / "_coverage"
    if cov_dir.is_dir():
        for d in sorted(cov_dir.iterdir()):
            if d.is_dir() and (d / f"{d.name}.dme").is_file():
                probes.append((d.name, d, "coverage"))
    if selected:
        wanted = set(selected)
        probes = [p for p in probes if p[0] in wanted]
    return probes


def parse_annotations(probe_dir):
    """Parse `// @cov <id> ...` and optional `// @seq p1,p2,...` right above `/proc/<name>()`."""
    checks = {}
    for file in sorted(probe_dir.glob("*.dm*")):
        if file.suffix not in (".dm", ".dme"):
            continue
        rel = file.relative_to(ROOT).as_posix()
        lines = file.read_text(encoding="utf-8-sig", errors="replace").splitlines()
        pending_cov = []
        pending_seq = []
        pending_note = ""
        for idx, line in enumerate(lines, 1):
            s = line.strip()
            if s.startswith("// @cov "):
                pending_cov.extend(s[8:].split())
            elif s.startswith("// @seq "):
                pending_seq = [p.strip().lower() for p in s[8:].split(",") if p.strip()]
            elif s.startswith("// @note "):
                pending_note = s[9:].strip()
            elif m := re.match(r"^/?(?:proc/)?([A-Za-z_]\w*)\s*\(", s):
                name = m[1].lower()
                if pending_cov or re.fullmatch(r"t\d+", name):
                    checks[name] = {
                        "file": rel,
                        "line": idx,
                        "targets": list(dict.fromkeys(pending_cov)),
                        "seq": pending_seq,
                        "note": pending_note,
                    }
                pending_cov, pending_seq, pending_note = [], [], ""
            elif s and not s.startswith("//"):
                pending_cov, pending_seq, pending_note = [], [], ""
    return checks


def kill_tree(pid):
    subprocess.call(
        ["taskkill", "/PID", str(pid), "/T", "/F"],
        creationflags=CREATE_NO_WINDOW,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def run_hidden(argv, cwd, timeout):
    proc = subprocess.Popen(
        argv,
        cwd=str(cwd),
        creationflags=CREATE_NO_WINDOW,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        out, err = proc.communicate(timeout=timeout)
        return proc.returncode, out.decode("utf-8", errors="replace"), err.decode("utf-8", errors="replace"), False
    except subprocess.TimeoutExpired:
        kill_tree(proc.pid)
        try:
            out, err = proc.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            out, err = b"", b""
        return -1, out.decode("utf-8", errors="replace"), err.decode("utf-8", errors="replace"), True


def normalize_numbers(text):
    def repl(m):
        try:
            v = float(m.group(0))
        except ValueError:
            return m.group(0)
        if abs(v) < 1e15 and v == int(v):
            return str(int(v))
        return f"{round(v, 6):g}"

    return re.sub(r"(?<![\w.])-?\d+(?:\.\d+)?(?![\w.])", repl, text)


def compare_values(oracle, ours):
    o = (oracle or "").replace("\r", "").strip()
    u = (ours or "").replace("\r", "").strip()
    if o == u:
        return "PASS"
    if normalize_numbers(o) == normalize_numbers(u):
        return "PASS_NUM"
    return "FAIL"


def parse_oracle(text):
    ordered = []
    for line in text.splitlines():
        if "=" not in line:
            continue
        k, v = line.split("=", 1)
        k = k.strip()
        if k:
            ordered.append((k, v))
    return ordered


def run_dd_oracle(dd_exe, work_dir, name, port, timeout):
    oracle_file = work_dir / f"oracle_{name}.txt"
    if oracle_file.exists():
        oracle_file.unlink()
    argv = [
        str(dd_exe),
        f"{name}.dmb",
        str(port),
        "-ip",
        "127.0.0.1",
        "-ports",
        str(port),
        "-nowebclient",
        "-trusted",
        "-invisible",
    ]
    params_file = work_dir / "launch.params"
    if params_file.is_file():
        argv += ["-params", params_file.read_text(encoding="utf-8").strip()]
    proc = subprocess.Popen(
        argv,
        cwd=str(work_dir),
        creationflags=CREATE_NO_WINDOW,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        deadline = time.monotonic() + timeout
        last_len = -1
        stable = 0
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                break
            if oracle_file.is_file():
                length = oracle_file.stat().st_size
                if length > 0 and length == last_len:
                    stable += 1
                else:
                    stable = 0
                last_len = length
                if stable >= 3:
                    break
            time.sleep(0.15)
        if proc.poll() is None:
            try:
                proc.wait(timeout=1.5)
            except subprocess.TimeoutExpired:
                pass
    finally:
        if proc.poll() is None:
            kill_tree(proc.pid)
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                pass
    if not oracle_file.is_file():
        return None
    return oracle_file.read_text(encoding="utf-8", errors="replace")


def discover_procs(engine_exe, dmb_path, work_dir, rss_mib):
    rc, out, err, timed_out = run_hidden(
        [str(engine_exe), str(dmb_path), "--auto", "--boot-max-rss-mib", str(rss_mib), "--boot-wall-limit", "30"],
        work_dir,
        35,
    )
    if timed_out:
        return {}
    procs = {}
    for m in re.finditer(r"(?m)^proc\[(\d+)\] path=/proc/([A-Za-z_][A-Za-z0-9_]*)\b", out):
        procs.setdefault(m[2].lower(), int(m[1]))
    return procs


def run_ours_check(engine_exe, dmb_path, work_dir, idxs, seq, rss_mib, timeout):
    argv = [str(engine_exe), str(dmb_path), "--auto", "--quiet"]
    if seq:
        argv += ["--exec-seq", ",".join(str(i) for i in idxs)]
    else:
        argv += ["--exec", str(idxs[0])]
    argv += ["--boot-max-rss-mib", str(rss_mib), "--boot-wall-limit", str(timeout)]
    params_file = work_dir / "launch.params"
    if params_file.is_file():
        argv += ["-params", params_file.read_text(encoding="utf-8").strip()]
    rc, out, err, timed_out = run_hidden(argv, work_dir, timeout + 5)
    diag = ""
    for line in err.splitlines():
        s = line.strip()
        if "unimplemented" in s or "[rustyond]" in s or "panicked at" in s:
            diag = s[:200]
            break
    if timed_out:
        return "OURS_TIMEOUT", "", diag
    if rc != 0 and "panicked at" in err:
        return "OURS_ERR", "", diag or "panic"
    if seq:
        matches = list(re.finditer(r"(?m)^SEQ proc\[(\d+)\] -> (.*?) \(tag 0x([0-9a-fA-F]{2})\)\s*$", out))
        if matches:
            last = matches[-1]
            val = "" if last[3].lower() == "00" and last[2] == "0" else last[2]
            return "OK", val, diag
        m = re.search(r"(?m)^SEQ proc\[\d+\] error: (.*)$", out)
        if m:
            return "OURS_ERR", m[1].strip(), diag
        return "OURS_NOEXEC", "", diag
    m = re.search(r'(?ms)^EXEC ok result="(.*?)" \(string\)\s*$', out)
    if m:
        return "OK", m[1], diag
    if re.search(r"(?m)^EXEC ok result=0 \(tag 0x00\)\s*$", out):
        return "OK", "", diag
    m = re.search(r"(?m)^EXEC ok result=(.*) \(tag 0x[0-9a-fA-F]{2}\)\s*$", out)
    if m:
        return "OK", m[1], diag
    m = re.search(r"(?m)^EXEC error: (.*)$", out)
    if m:
        return "OURS_ERR", m[1].strip(), diag
    return "OURS_NOEXEC", "", diag


def copy_probe_tree(probe_dir, work_root, name):
    # Preserve relative ../_shared/oracle.dm and ../../_shared/oracle.dm includes cleanly.
    shared_src = ROOT / "tests/probes_diff/_shared"
    shutil.copytree(shared_src, work_root / "_shared", dirs_exist_ok=True)
    if probe_dir.parent.name == "_coverage":
        dest = work_root / "_coverage" / name
    else:
        dest = work_root / name
    shutil.copytree(probe_dir, dest)
    return dest


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--engine", required=True, type=Path, help="Path to byond-dmb.exe")
    ap.add_argument("--out", required=True, type=Path, help="Output JSON path for fixture results")
    ap.add_argument("--probe", action="append", default=[], help="Limit to specific probe name(s) (repeatable or comma-separated)")
    ap.add_argument("--byond-bin", type=Path, default=DEFAULT_BYOND_BIN)
    ap.add_argument("--port-base", type=int, default=29920, help="Base loopback port for dd.exe (29920..29959)")
    ap.add_argument("--rss-mib", type=int, default=2048)
    ap.add_argument("--oracle-timeout", type=int, default=20)
    ap.add_argument("--ours-timeout", type=int, default=30)
    ap.add_argument("--work-dir", type=Path, default=None, help="Optional parent directory for temporary build folders")
    args = ap.parse_args()

    selected = [p.strip() for item in args.probe for p in item.split(",") if p.strip()]
    probes = find_probes(selected or None)
    if not probes:
        print("No coverage probes found.", file=sys.stderr)
        return 2

    dm_exe = args.byond_bin / "dm.exe"
    dd_exe = args.byond_bin / "dd.exe"
    engine_exe = args.engine.resolve()
    if not dm_exe.is_file() or not dd_exe.is_file():
        print(f"BYOND binaries not found in {args.byond_bin}", file=sys.stderr)
        return 2
    if not engine_exe.is_file():
        print(f"Engine binary not found: {engine_exe}", file=sys.stderr)
        return 2

    _, banner_out, banner_err, _ = run_hidden([str(dm_exe)], ROOT, 10)
    byond_version = next((l.strip() for l in (banner_out + "\n" + banner_err).splitlines() if l.strip()), "unknown")
    engine_sha = hashlib.sha256(engine_exe.read_bytes()).hexdigest()

    parent_tmp = args.work_dir
    if parent_tmp:
        parent_tmp.mkdir(parents=True, exist_ok=True)
    results = []
    probe_summaries = []
    totals = defaultdict(int)

    with tempfile.TemporaryDirectory(prefix="wp186-cov-", dir=str(parent_tmp) if parent_tmp else None) as tmp:
        work_root = Path(tmp)
        for idx, (name, probe_dir, bucket) in enumerate(probes):
            port = args.port_base + (idx % 40)
            ann = parse_annotations(probe_dir)
            dest = copy_probe_tree(probe_dir, work_root, name)
            print(f"[{idx+1}/{len(probes)}] {name} ({bucket}) port={port} ...", flush=True)
            rc, cout, cerr, timed_out = run_hidden([str(dm_exe), f"{name}.dme"], dest, 120)
            dmb = dest / f"{name}.dmb"
            if timed_out or not dmb.is_file():
                tail = " | ".join(l.strip() for l in (cout + "\n" + cerr).splitlines() if "error" in l.lower())[:240]
                print(f"  COMPILE_ERR: {tail}", flush=True)
                totals["COMPILE_ERR"] += 1
                probe_summaries.append({"probe": name, "bucket": bucket, "status": "COMPILE_ERR", "detail": tail})
                continue

            oracle_text = run_dd_oracle(dd_exe, dest, name, port, args.oracle_timeout)
            if oracle_text is None:
                print("  ORACLE_FAIL: dd.exe produced no oracle file", flush=True)
                totals["ORACLE_FAIL"] += 1
                probe_summaries.append({"probe": name, "bucket": bucket, "status": "ORACLE_FAIL"})
                continue

            oracle_rows = parse_oracle(oracle_text)
            proc_map = discover_procs(engine_exe, dmb, dest, args.rss_mib)
            p_pass = p_fail = p_err = 0
            for label, oval in oracle_rows:
                key = label.lower()
                meta = ann.get(key, {"file": (probe_dir / f"{name}.dme").relative_to(ROOT).as_posix(), "line": 1, "targets": [], "seq": [], "note": ""})
                seq_names = meta.get("seq") or []
                if seq_names:
                    idxs = [proc_map[p] for p in seq_names if p in proc_map]
                    missing = len(idxs) != len(seq_names)
                else:
                    missing = key not in proc_map
                    idxs = [proc_map[key]] if not missing else []

                if missing:
                    status, uval, diag = "OURS_NOPROC", "", ""
                else:
                    ostatus, uval, diag = run_ours_check(engine_exe, dmb, dest, idxs, bool(seq_names), args.rss_mib, args.ours_timeout)
                    if ostatus == "OK":
                        status = compare_values(oval, uval)
                        if status in ("PASS", "PASS_NUM") and "unimplemented" in diag.lower():
                            status = "OURS_UNIMPL"
                    else:
                        status = ostatus

                if status in ("PASS", "PASS_NUM"):
                    p_pass += 1
                    totals["PASS"] += 1
                elif status == "FAIL":
                    p_fail += 1
                    totals["FAIL"] += 1
                else:
                    p_err += 1
                    totals[status] += 1

                results.append({
                    "probe": name,
                    "bucket": bucket,
                    "check": label,
                    "file": meta["file"],
                    "line": meta["line"],
                    "targets": meta["targets"],
                    "status": status,
                    "oracle": oval,
                    "ours": uval,
                    "diag": diag,
                    "note": meta["note"],
                })
                if status not in ("PASS", "PASS_NUM") or diag:
                    print(f"  {status:10s} {name}.{label}: oracle={oval!r} ours={uval!r}" + (f" diag={diag}" if diag else ""), flush=True)
            print(f"  -> {name}: PASS={p_pass} FAIL={p_fail} ERR={p_err}", flush=True)
            probe_summaries.append({"probe": name, "bucket": bucket, "status": "OK", "pass": p_pass, "fail": p_fail, "err": p_err})

    by_row = {}
    for item in results:
        for row_id in item["targets"]:
            entry = by_row.setdefault(row_id, {"pass": [], "fail": []})
            bucket_key = "pass" if item["status"] in ("PASS", "PASS_NUM") else "fail"
            entry[bucket_key].append({
                "probe": item["probe"],
                "check": item["check"],
                "file": item["file"],
                "line": item["line"],
                "status": item["status"],
                "oracle": item["oracle"],
                "ours": item["ours"],
                "diag": item["diag"],
                "note": item["note"],
            })

    payload = {
        "engine_name": engine_exe.name,
        "engine_sha256": engine_sha,
        "byond_version": byond_version,
        "totals": dict(totals),
        "probes": probe_summaries,
        "checks": results,
        "by_row": by_row,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"\nSummary: {dict(totals)} | {len(by_row)} matrix rows covered -> {args.out}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
