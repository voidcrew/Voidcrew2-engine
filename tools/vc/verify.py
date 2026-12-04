"""Verify a release engine against a pinned base on a gated Windows host."""
import argparse
from collections import Counter
import json
import msvcrt
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import sys
import time

from measurements import BENCHES, digest, kill_children_on_exit

ROOT = Path(__file__).resolve().parents[2]
PROBES = ROOT / "tests/probes_diff"
WORKER = Path(__file__).with_name("measurements.py")
PS = ["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]
PY = [sys.executable, "-B"]
ENGINE_ONLY = {"bridge": "run_bridge.py", "jobs": "run_jobs.py", "planet_bridge": "run_planet.py",
           "planet_v2": "run_planet_v2.py", "level": "run_level.py"}
STAGES = ("unit", "engines", "diff", "diff-tick", "boots", "micro")
# The tick collector replaces the small-world collector past 200,000 ids, so a full game
# runs it while the suite, left alone, never does. diff-tick forces it on, in guard mode.
TICK_COLLECTOR = {"RUSTYOND_TEST_GC_THRESHOLD": "0", "RUSTYOND_LARGE_GC": "guard"}


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def save(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")


def metric(values):
    return f"{statistics.median(values):.3f} [{min(values):.3f}, {max(values):.3f}]"


def count_rows(rows):
    counts = Counter(r["Status"] for r in rows)
    return (f"{counts['PASS'] + counts['PASS_NUM']} pass, {counts['FAIL'] + counts['OURS_ERR']} fail, "
            f"{counts['DRIVER'] + counts['ORACLE_ERR']} N/A, {counts['SKIPPED']} skipped")


class Verifier:
    def __init__(self, args):
        self.a = args
        self.out = args.out
        self.binaries = {"base": args.base, "candidate": args.candidate}
        self.table = []
        temporary = self.out / "temp"
        temporary.mkdir()
        # Compare normal release configurations even when invoked from a profiling shell.
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(("RUSTYOND_", "RUSTDREAM_"))}
        self.env.update(TMP=str(temporary), TEMP=str(temporary), CARGO_NET_OFFLINE="true",
                        CARGO_TARGET_DIR=str(ROOT / "target"), PYTHONDONTWRITEBYTECODE="1",
                        RUSTYOND_READONLY_CONFIG_ORACLE="1")
        if args.tiles:
            self.env["RUSTYOND_TILES"] = args.tiles
        self.packs = sorted(p.parent.name for p in PROBES.glob("*/*.dme")
                            if p.stem == p.parent.name)

    def gate(self, kind, command):
        return [*PY, self.a.gate, "run", kind, "--owner", self.a.owner, "--", *command]

    def run(self, name, kind, command, cwd=ROOT, env=None):
        log = self.out / (name + ".log")
        print(f"  {name} ({kind})", flush=True)
        with log.open("wb") as stream, subprocess.Popen(
            self.gate(kind, command), cwd=cwd, env={**self.env, **(env or {})}, stdin=subprocess.DEVNULL,
            stdout=stream, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
        ) as child:
            while True:
                try:
                    code = child.wait(timeout=40)
                    break
                except subprocess.TimeoutExpired:
                    with log.open("rb") as tail:
                        tail.seek(max(0, log.stat().st_size - 2048))
                        lines = tail.read().decode(errors="replace").splitlines()
                    print(f"  {name} active | {(lines or ['waiting'])[-1][:130]}", flush=True)
        if code:
            raise RuntimeError(f"{name} exited {code}, see {log}")
        return log

    def result(self, check, base, candidate, verdict="PASS"):
        self.table.append([check, base, candidate, verdict])

    def unit(self):
        # The second pass enables the thread-phase checks (phase.rs), which are compiled
        # out of a normal build.
        for name, label, extra in (("unit", "Release tests", []),
                                   ("unit-checked-phase", "Release tests, checked-phase", ["--features", "checked-phase"])):
            start = time.monotonic()
            log = self.run(name, "cargo", ["cargo", "test", "--release", "--offline", "--locked", *extra])
            stats = re.findall(r"test result: ok\. (\d+) passed; 0 failed; (\d+) ignored",
                               log.read_text(encoding="utf-8", errors="replace"))
            if not stats or not sum(int(n) for n, _ in stats):
                raise RuntimeError(f"cargo produced no passing test counts ({name})")
            self.result(label, "-", f"{sum(int(n) for n, _ in stats)} passed, "
                        f"{sum(int(n) for _, n in stats)} ignored, {time.monotonic() - start:.0f} s")

    def suite(self, *args):
        return [*PS, PROBES / "run_diff.ps1", "-Jobs", "1", "-Quiet", *args]

    def compile_suite(self, packs=None):
        args = ["-CompileTo", self.out / "compiled.xml", "-RuntimePath", self.a.candidate]
        if packs:
            args.extend(["-Probe", ",".join(packs)])
        self.run("compile-suite", "cargo", self.suite(*args))

    def engines(self):
        dm = Path(self.env.get("BYOND_BIN", r"C:\Program Files (x86)\BYOND\bin")) / "dm.exe"
        for pack, script in {**ENGINE_ONLY, "varbind": "run_varbind.py"}.items():
            cwd = PROBES / pack
            log = self.run("compile-" + pack, "cargo", [dm, pack + ".dme"], cwd)
            if b"0 errors" not in log.read_bytes() or not (cwd / (pack + ".dmb")).is_file():
                raise RuntimeError(f"{pack} failed to compile, see {log}")
            args = ["--parent", self.a.base] if pack == "varbind" else ["--skip-compile"]
            self.run(pack, "probe", [*PY, cwd / script, "--runtime", self.a.candidate, *args])
            self.result(pack, "-", "passed")

    def suite_rows(self, label, exe, env=None, reuse="-OfflineOracle"):
        rows_file = self.out / (label + "-rows.json")
        self.run(label + "-suite", "probe", self.suite(
            "-UseCompiled", self.out / "compiled.xml", "-RuntimePath", exe, "-RowsPath", rows_file,
            "-ProbeRssMiB", "1024", "-OraclePort", str(self.a.port), "-OracleTimeoutSec", "30", reuse), env=env)
        rows = read_json(rows_file)
        index = {(r["Probe"], r["Check"]): r for r in rows}
        if len(index) != len(rows) or {k[0] for k in index} != set(self.packs):
            raise RuntimeError(f"duplicate rows or incomplete pack coverage: {rows_file}")
        return index

    def diff_tick(self):
        # The candidate against itself: its normal run (from the diff stage when it ran)
        # and a second run with the tick collector forced on in guard mode.
        normal_file = self.out / "candidate-rows.json"
        if normal_file.is_file():
            normal = {(r["Probe"], r["Check"]): r for r in read_json(normal_file)}
        else:
            normal = self.suite_rows("candidate", self.a.candidate, reuse="-ReuseOracle")
        tick = self.suite_rows("candidate-tick", self.a.candidate, TICK_COLLECTOR)
        changes = [{"pack": k[0], "case": k[1], "normal": normal.get(k), "tick": tick.get(k)}
                   for k in sorted(normal.keys() | tick.keys()) if normal.get(k) != tick.get(k)]
        save(self.out / "tick-differences.json", {"env": TICK_COLLECTOR, "changes": changes})
        for c in changes:
            status = [(row or {}).get("Status", "missing") for row in (c["normal"], c["tick"])]
            detail = str((c["tick"] or {}).get("Detail") or "")[:160]
            print(f"  DIFF-TICK {c['pack']} {c['case']}: {status[0]} -> {status[1]} {detail}", flush=True)
        self.result("Tick collector (guard)", count_rows(normal.values()), count_rows(tick.values()),
                    "FAIL" if changes else "PASS")
        self.result("Tick collector row changes", str(len(normal)), f"{len(tick)} rows, {len(changes)} changed",
                    "FAIL" if changes else "PASS")

    def diff(self):
        # One native oracle per pack and an identical DMB and directory for both runs.
        # Never import the path-dependent savefile cache, even when this checkout is reused.
        (PROBES / "savefileedge/oracle_savefileedge.key").unlink(missing_ok=True)
        if self.a.oracle_cache and self.a.oracle_cache != PROBES:
            for pack in self.packs:
                if pack == "savefileedge":
                    continue
                files = (f"oracle_{pack}.key", f"oracle_{pack}.txt", "dd_stdout.txt", "dd_stderr.txt")
                src = self.a.oracle_cache / pack
                if all((src / f).is_file() for f in files):
                    for f in files:
                        shutil.copyfile(src / f, PROBES / pack / f)
        tables = []
        for label, exe in self.binaries.items():
            rows_file = self.out / (label + "-rows.json")
            self.run(label + "-suite", "probe", self.suite(
                "-UseCompiled", self.out / "compiled.xml", "-RuntimePath", exe, "-RowsPath", rows_file,
                "-ProbeRssMiB", "1024", "-OraclePort", str(self.a.port), "-OracleTimeoutSec", "30",
                "-ReuseOracle" if label == "base" else "-OfflineOracle"))
            rows = read_json(rows_file)
            index = {(r["Probe"], r["Check"]): r for r in rows}
            if len(index) != len(rows) or {k[0] for k in index} != set(self.packs):
                raise RuntimeError(f"duplicate rows or incomplete pack coverage: {rows_file}")
            tables.append(index)
        base, candidate = tables
        changes = [{"pack": k[0], "case": k[1], "base": base.get(k), "candidate": candidate.get(k)}
                   for k in sorted(base.keys() | candidate.keys()) if base.get(k) != candidate.get(k)]
        allowed = {"PASS", "PASS_NUM", "FAIL", "OURS_ERR", "ORACLE_ERR", "DRIVER"}
        invalid = []
        for label, index in zip(self.binaries, tables):
            for (pack, case), row in index.items():
                if row["Status"] == "SKIPPED" and case == "<prepare>" and pack in {*ENGINE_ONLY, "byondapi"}:
                    continue
                if row["Status"] not in allowed:
                    invalid.append([label, pack, case, row["Status"]])
            for check in ("T19", "T41"):
                if ("savefileedge", check) not in index:
                    invalid.append([label, "savefileedge", check, "missing"])
        save(self.out / "differences.json", {"changes": changes, "invalid": invalid})
        self.result("Differential", count_rows(base.values()), count_rows(candidate.values()),
                    "FAIL" if changes or invalid else "PASS")
        self.result("Differential row changes", str(len(base)), f"{len(candidate)} rows, {len(changes)} changed",
                    "FAIL" if changes else "PASS")

    def comparison(self, name, values, limit=False):
        base, cand = (values[k] for k in self.binaries)
        base_median, candidate_median = statistics.median(base), statistics.median(cand)
        delta = (candidate_median / base_median - 1) * 100
        exceeds_limit = limit and candidate_median > base_median * 1.03
        self.result(name, metric(base), f"{metric(cand)} ({delta:+.2f}%)",
                    "FAIL" if exceeds_limit else "PASS")

    def boots(self):
        boots = []
        for pair in range(1, self.a.boots + 1):
            for name, exe in self.binaries.items():
                label = f"boot-{pair}-{name}"
                # Reset the private copy before acquiring the world slot.
                self.run(label, "fixture", [*PY, WORKER, "fixture", self.a.fixture, self.out,
                         *self.gate("world", [*PY, WORKER, "boot", exe, self.out, label])])
                row = read_json(self.out / (label + ".json"))
                row.update(pair=pair, engine=name)
                boots.append(row)
                save(self.out / "boots.json", boots)
        if len({r["dmb_sha256"] for r in boots}) != 1:
            raise RuntimeError("fixture DMB changed between boots")
        for key, label in (("wall_s", "Master wall (s)"), ("cpu_s", "Process CPU (s)"),
                           ("peak_mib", "Peak RSS (MiB)")):
            self.comparison(label, {k: [r[key] for r in boots if r["engine"] == k] for k in self.binaries},
                            limit=key != "cpu_s")

    def micro(self):
        path = self.out / "micro.json"
        self.run("micro", "probe", [*PY, WORKER, "micro", self.a.base, self.a.candidate, path])
        benches = read_json(path)
        for name in BENCHES:
            self.comparison(name + " (ms)", benches[name])

    def execute(self):
        hashes = {name: digest(path) for name, path in self.binaries.items()}
        save(self.out / "inputs.json", {"options": vars(self.a) | {
            k: str(v) for k, v in vars(self.a).items() if isinstance(v, Path)}, "sha256": hashes})
        compiled = False
        for stage in self.a.stages:
            try:
                if stage in ("diff", "diff-tick", "micro") and not compiled:
                    diffs = {"diff", "diff-tick"} & set(self.a.stages)
                    self.compile_suite(None if diffs else BENCHES)
                    compiled = True
                getattr(self, stage.replace("-", "_"))()
            except (OSError, ValueError, RuntimeError, KeyError) as exc:
                self.result(stage, "-", str(exc), "FAIL")
            save(self.out / "summary.json", self.table)
        if hashes != {name: digest(path) for name, path in self.binaries.items()}:
            self.result("Binary identity", "-", "executable changed during verification", "FAIL")
        save(self.out / "summary.json", self.table)
        print("\nCheck | Base | Candidate | Result")
        for row in self.table:
            print(" | ".join(row))
        return int(any(r[-1] == "FAIL" for r in self.table))


def existing(path):
    return Path(path).resolve(strict=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gate", required=True, type=existing, help="path to rdheavy/heavy.py")
    parser.add_argument("--owner", required=True, help="gate owner assigned to this run")
    parser.add_argument("--base", required=True, type=existing)
    parser.add_argument("--candidate", required=True, type=existing)
    parser.add_argument("--fixture", required=True, type=existing, help="read-only compiled Voidcrew checkout")
    parser.add_argument("--out", required=True, type=Path, help="new results directory")
    parser.add_argument("--oracle-cache", type=existing, help="optional tests/probes_diff cache to seed")
    parser.add_argument("--port", required=True, type=int, help="assigned port for serial DD oracles")
    parser.add_argument("--tiles", choices=["all"], help="explicit tile-store configuration for both engines")
    parser.add_argument("--boots", type=int, default=5, help="alternating pairs (minimum 3)")
    parser.add_argument("--stages", nargs="+", choices=STAGES, default=list(STAGES))
    args = parser.parse_args()
    args.out = args.out.resolve()
    if args.boots < 3 or not 1 <= args.port <= 65535 or len(args.stages) != len(set(args.stages)):
        parser.error("need at least three pairs, a valid port and unique stages")
    if args.out.is_relative_to(args.fixture) or args.out.is_relative_to(PROBES):
        parser.error("output must be outside the fixture and probe trees")
    if not (args.fixture / "tgstation.dmb").is_file():
        parser.error("fixture must contain tgstation.dmb")
    kill_children_on_exit()
    # Compilation, native oracle files and path-sensitive savefiles are checkout-local.
    lock = ROOT / "target/vc-verify.lock"
    lock.parent.mkdir(exist_ok=True)
    with lock.open("a+b") as handle:
        handle.seek(0)
        try:
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        except OSError:
            parser.error("another verifier owns this checkout")
        args.out.mkdir(parents=True)
        return Verifier(args).execute()


if __name__ == "__main__":
    sys.exit(main())
