"""Compare every v2 placement in order, varying worker count and drain batch size."""
import argparse
import hashlib
from collections import Counter
import json
import os
from pathlib import Path
import re
import subprocess

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
KINDS = {"eager", "objects", "mobs", "spawners", "megafauna", "anomalies", "bleed", "links", "ruins"}


def run(cmd, env):
    process = subprocess.run(cmd, cwd=HERE, env=env, capture_output=True, timeout=60,
                             stdin=subprocess.DEVNULL, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    log = (process.stdout + process.stderr).decode(errors="replace")
    if process.returncode:
        raise RuntimeError(log)
    return log


def check_variant_weights():
    # WP-34's conditional suffix roll has a separate probability for no roll.
    # Compare the multiset of exported tickets, including the unnumbered state.
    tables = {
        "asteroid/planetary_basalt/lava_land_surface": ("basalt", 15),
        "asteroid/snow/breathable": ("snow", 20),
        "dirt/jungle/wasteland": ("wasteland", 15),
    }
    expected = {}
    for path, (base, chance) in tables.items():
        weights = Counter({base + str(i): chance for i in range(13)})
        weights[base] = 13 * (100 - chance)
        expected["/turf/open/misc/" + path] = weights
    for path, base, endings in [
        ("misc/wasteland", "wasteland", range(1, 34)),
        ("misc/dust", "dust", range(1, 3)),
        ("floor/plating/rubble", "rubble", ("full", "slab", "plate", "pillar")),
        ("floor/plating/tunnel", "tunnel", ("intact", "dirty", "rusty", "chess", "chess2",
                                           "hole", "wastelandfull", "wastelandfullvar", "wasteland")),
    ]:
        expected["/turf/open/" + path] = Counter(base + str(e) for e in endings)
    seen = set()
    for fixture in (HERE / "recipes").glob("*.json"):
        rows = json.loads(fixture.read_text(encoding="utf-8"))["tile_classes"]
        for path in expected.keys() & rows.keys():
            got = Counter(state for _, state in rows[path]["icon_variants"])
            want = expected[path]
            if got.keys() != want.keys() or any(got[s] * want.total() != want[s] * got.total() for s in want):
                raise ValueError(f"{fixture.name} has incorrect {path} variant weights")
            seen.add(path)
    if seen != expected.keys():
        raise ValueError(f"missing reviewed variants: {expected.keys() - seen}")


EXPORT_PLANETS = (
    ("lava", "lava", "lava"),
    ("ice", "ice", "snow"),
    ("beach", "beach", "beach"),
    ("jungle", "jungle", "jungle"),
    ("wasteland", "wasteland", "wasteland"),
    ("snow_deep", "ice_deep", "snow_deep"),
)


def export_recipes(source: Path):
    """Reproducibly write all six tests/probes_diff/planet_v2/recipes/*.json files
    from either a rd_write_planet_preview planet-settings.json file or a
    classic_parity bench output directory containing spec_*.json."""
    out_dir = HERE / "recipes"
    out_dir.mkdir(parents=True, exist_ok=True)
    if source.is_file():
        data = json.loads(source.read_text(encoding="utf-8"))
        planets = data["planets"]
        for file_stem, preview_key, _ in EXPORT_PLANETS:
            spec = planets[preview_key]["spec"]
            (out_dir / f"{file_stem}.json").write_text(
                json.dumps(spec, separators=(",", ":")) + "\n", encoding="utf-8"
            )
    elif source.is_dir():
        for file_stem, _, parity_key in EXPORT_PLANETS:
            src_file = source / f"spec_{parity_key}.json"
            if not src_file.is_file():
                raise FileNotFoundError(f"missing {src_file}")
            spec = json.loads(src_file.read_text(encoding="utf-8"))
            (out_dir / f"{file_stem}.json").write_text(
                json.dumps(spec, separators=(",", ":")) + "\n", encoding="utf-8"
            )
    else:
        raise FileNotFoundError(f"export source does not exist: {source}")
    print(f"EXPORTED {len(EXPORT_PLANETS)} recipe specs to {out_dir}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, default=ROOT / "target/release/byond-dmb.exe")
    parser.add_argument("--skip-compile", action="store_true")
    parser.add_argument("--stack-only", action="store_true", help="exercise the three-level caller only")
    parser.add_argument(
        "--export-from",
        type=Path,
        default=None,
        help="reproducibly write all six recipes/*.json from a planet-settings.json or classic_parity dir",
    )
    args = parser.parse_args()
    if args.export_from is not None:
        export_recipes(args.export_from)
        check_variant_weights()
        return
    check_variant_weights()
    env = dict(os.environ, RUSTYOND_BRIDGE="1", RUSTYOND_BRIDGE_DISABLE="", RUSTYOND_JOB_LATENCY="2",
               RUSTYOND_BRIDGE_TEST="1", RUSTYOND_TILES="all")
    if not args.skip_compile:
        dm = Path(os.environ.get("BYOND_BIN", r"C:\Program Files (x86)\BYOND\bin")) / "dm.exe"
        log = run([dm, "planet_v2.dme"], env)
        if "0 errors, 0 warnings" not in log:
            raise RuntimeError(log)
    command = [args.runtime.resolve(), "planet_v2.dmb", "--auto", "--boot-max-rss-mib", "512",
               "--boot-wall-limit", "45"]
    mapping = run(command, env)
    stack_procs = [re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", mapping)[1]
                   for name in ("start_stack", "finish_stack")]
    stack_receipt = None
    for workers in (0, 4):
        log = run([*command, "--quiet", "--jobs", str(workers), "--exec-seq", ",".join(stack_procs),
                   "--exec-seq-until", "done:"], env)
        done = re.search(r" -> done:stack ([0-9a-f]{16} (?:[0-9a-f]{16},){2}[0-9a-f]{16} [0-9a-f]{32}) \(tag 0x06\)", log)
        if not done or stack_receipt is not None and stack_receipt != done[1]:
            raise RuntimeError(log[-8000:])
        stack_receipt = done[1]
        print(f"PASS stack workers={workers} {stack_receipt}", flush=True)
    if args.stack_only:
        return
    procs = [re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", mapping)[1]
             for name in ("start_plan", "finish_plan")]
    baseline = None
    for workers, chunk in [(0, 17), (4, 101), (4, 1)]:
        log = run([*command, "--quiet", "--jobs", str(workers), "--exec-seq", ",".join(procs),
                   "--exec-seq-until", "done:"], dict(env, PLANET_TEST_CHUNK=str(chunk)))
        done = re.search(r" -> done:ok ([0-9a-f]{16}) ([0-9a-f]{32}) ([0-9a-f]{16}) \(tag 0x06\)", log)
        rows = re.findall(r"V2 (\w+) (\d+) ([0-9a-f]{32})", log)
        if not done or " -> started (tag 0x06)" not in log or len(rows) != len(KINDS) or {r[0] for r in rows} != KINDS:
            raise RuntimeError(log[-8000:])
        receipt = (done.groups(), rows)
        if baseline is not None and receipt != baseline:
            raise RuntimeError(f"different plan: {baseline} != {receipt}")
        baseline = receipt
        print(f"PASS workers={workers} chunk={chunk} hash={done[1]} dump={done[2]} world={done[3]} "
              + " ".join(f"{k}={n}" for k, n, _ in rows), flush=True)

    export_procs = [re.search(rf"(?m)^proc\[(\d+)\] path=/proc/{name}\b", mapping)[1]
                    for name in ("start_export", "finish_export")]
    for (planet, _, _), seed in zip(EXPORT_PLANETS, range(410001, 416001, 1000)):
        expected = None
        for workers, chunk in ((0, 67), (4, 173)):
            log = run([*command, "--quiet", "--jobs", str(workers), "--exec-seq", ",".join(export_procs),
                       "--exec-seq-until", "done:"],
                      dict(env, PLANET_TEST_RECIPE=planet, PLANET_TEST_CHUNK=str(chunk), PLANET_TEST_SEED=str(seed)))
            placed = re.search(rf"PLACED {planet} ([\d.eE+-]+) ([\d.eE+-]+) ([\d.eE+-]+) (\d+) (\d+) ([0-9a-f]{{16}})", log)
            if not placed or " -> done:placed (tag 0x06)" not in log:
                raise RuntimeError(log[-8000:])
            terrain = re.findall(rf"TERRAIN {planet} (\S+) (\d+)", log)
            if sum(int(n) for _, n in terrain) != 15129:
                raise RuntimeError("incomplete terrain census")
            census = hashlib.sha256(json.dumps(sorted(terrain)).encode()).hexdigest()
            result = placed.groups()[3:]
            if expected is not None and expected != result:
                raise RuntimeError(f"{planet} changed with worker count: {expected} != {result}")
            counts = re.findall(rf"IMAGE {planet} (\S+) (\d+)", log)
            if sum(int(n) for _, n in counts) != int(placed[4]):
                raise RuntimeError(f"image census disagrees with {placed[0]}")
            if workers == 4:
                for path, n in counts:
                    print(f"IMAGE {planet} {path} {n}")
            expected = result
            print(f"PASS {placed[0]} workers={workers} verified=15129 census={census}", flush=True)


if __name__ == "__main__":
    main()
