"""Measure live appearance-table growth across overlayplanes_long on rustyond.

Builds a small wrapper around overlayplanes_long.dm that runs:
  1. Each probe proc t1..t43, taking a [mem] census sample after each one.
  2. Dedicated 10 / 40 / 100 plane-change growth checks for key shapes
     (basic MA, nested MODsuit, emissive+blocker, managed_overlays, transform,
     filter tag drift, color case mismatch, nested-row color matrix).

If appearances are properly deduplicated across the 3-level plane cycle, the
entry count after 10, 40, and 100 plane changes should plateau (0 growth from
10->40 and 40->100).
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
MEM_LINE_RE = re.compile(r"^\[mem-detail\]\s+(\{.*\})\s*$")


WRAPPER_TAIL = r"""
/proc/req_mem(tag)
	var/req_path = "mem_req.json"
	fdel(req_path)
	text2file("{\"tag\":\"[tag]\"}", req_path)
	sleep(1)

/proc/measure_cycle(label, kind)
	var/obj/carrier/o = new()
	var/cur_pl = TEST_EMISSIVE_PLANE
	var/mutable_appearance/m1
	var/mutable_appearance/m2
	if(kind == "basic")
		m1 = mk_ma('probe.dmi', "cyc_b", -5, cur_pl)
		o.overlays += m1
	else if(kind == "nested")
		m2 = mk_ma('probe.dmi', "cyc_ne", FLOAT_LAYER, cur_pl)
		m1 = mk_ma('probe.dmi', "cyc_nc", -10, FLOAT_PLANE, KEEP_TOGETHER)
		m1.overlays += m2
		o.overlays += m1
	else if(kind == "emissive")
		m1 = tg_emissive_app('probe.dmi', "cyc_em", 0, -5)
		m2 = tg_emissive_blocker('probe.dmi', "cyc_eb", 0, -5)
		o.overlays += list(m1, m2)
	else if(kind == "transform")
		m1 = mk_ma('probe.dmi', "cyc_tr", -5, cur_pl)
		var/matrix/mat = matrix()
		mat.Scale(1.5, 0.75)
		mat.Turn(90)
		m1.transform = mat
		o.overlays += m1
	else if(kind == "filter_tag")
		m1 = mk_ma('probe.dmi', "cyc_ft", -5, cur_pl)
		m1.filters += filter(type = "blur", size = 1)
		m1.filters += filter(type = "blur", size = 2)
		m1.filters -= m1.filters[1]
		o.overlays += m1
	else if(kind == "color_case")
		m1 = mk_ma('probe.dmi', "cyc_cc", -5, cur_pl)
		m1.color = "#FF0000"
		o.overlays += m1
	else if(kind == "color_rows")
		m1 = mk_ma('probe.dmi', "cyc_cr", -5, cur_pl)
		m1.color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,0.5,0), list(0,0,0,1))
		o.overlays += m1

	req_mem("[label]_0")
	for(var/i in 1 to 100)
		var/next_off = i % 3
		var/next_pl = TEST_EMISSIVE_PLANE - (next_off * TEST_PLANE_RANGE)
		if(kind == "basic" || kind == "transform")
			o.overlays -= m1
			m1.plane = next_pl
			o.overlays += m1
		else if(kind == "nested")
			o.overlays -= m1
			var/list/ch = m1.overlays.Copy()
			m1.overlays.Cut()
			for(var/x in ch)
				var/mutable_appearance/cm = new(x)
				cm.plane = next_pl
				m1.overlays += cm
			o.overlays += m1
		else if(kind == "emissive")
			o.overlays -= list(m1, m2)
			m1.plane = next_pl
			m2.plane = next_pl
			o.overlays += list(m1, m2)
		else if(kind == "filter_tag")
			var/mutable_appearance/cut_f = mk_ma('probe.dmi', "cyc_ft", -5, cur_pl)
			cut_f.filters = filter(type = "blur", size = 2)
			o.overlays -= cut_f
			cur_pl = next_pl
			var/mutable_appearance/add_f = mk_ma('probe.dmi', "cyc_ft", -5, cur_pl)
			add_f.filters += filter(type = "blur", size = 1)
			add_f.filters += filter(type = "blur", size = 2)
			add_f.filters -= add_f.filters[1]
			o.overlays += add_f
		else if(kind == "color_case")
			var/mutable_appearance/cut_c = mk_ma('probe.dmi', "cyc_cc", -5, cur_pl)
			cut_c.color = "#ff0000"
			o.overlays -= cut_c
			cur_pl = next_pl
			var/mutable_appearance/add_c = mk_ma('probe.dmi', "cyc_cc", -5, cur_pl)
			add_c.color = "#FF0000"
			o.overlays += add_c
		else if(kind == "color_rows")
			var/mutable_appearance/cut_r = mk_ma('probe.dmi', "cyc_cr", -5, cur_pl)
			cut_r.color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,0.5,0), list(0,0,0,1))
			o.overlays -= cut_r
			cur_pl = next_pl
			var/mutable_appearance/add_r = mk_ma('probe.dmi', "cyc_cr", -5, cur_pl)
			add_r.color = list(list(1,0,0,0), list(0,0.5,0,0), list(0,0,0.5,0), list(0,0,0,1))
			o.overlays += add_r
		if(i == 10 || i == 40 || i == 100)
			world.log << "CYCLE [label] step=[i] overlays=[length(o.overlays)]"
			req_mem("[label]_[i]")

/world/New()
	..()
	spawn(1)
		req_mem("start")
		for(var/kind in list("basic", "nested", "emissive", "transform", "filter_tag", "color_case", "color_rows"))
			measure_cycle(kind, kind)
		for(var/n in 1 to 43)
			var/p = text2path("/proc/t[n]")
			if(p)
				call(p)()
				req_mem("T[n]")
		world.log << "MEM_CHECK_DONE"
		del(world)
"""


def find_dm() -> Path:
    env_bin = os.environ.get("BYOND_BIN")
    candidates = []
    if env_bin:
        candidates.append(Path(env_bin) / "dm.exe")
    candidates.append(Path(r"C:\Program Files (x86)\BYOND\bin\dm.exe"))
    for c in candidates:
        if c.exists():
            return c
    raise FileNotFoundError("dm.exe not found; set BYOND_BIN")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--engine", required=True, help="Path to byond-dmb executable")
    ap.add_argument("--json-out", help="Optional path to write full JSON summary")
    args = ap.parse_args()

    engine = Path(args.engine).resolve()
    if not engine.exists():
        print(f"engine not found: {engine}", file=sys.stderr)
        return 2
    dm = find_dm()

    with tempfile.TemporaryDirectory(prefix="overlayplanes_mem_") as td:
        work = Path(td)
        shutil.copy2(HERE / "probe.dmi", work / "probe.dmi")
        shutil.copy2(HERE / "overlayplanes_long.dm", work / "overlayplanes_long.dm")
        dme = work / "mem_probe.dme"
        dme.write_text('#include "overlayplanes_long.dm"\n' + WRAPPER_TAIL, encoding="utf-8")

        comp = subprocess.run(
            [str(dm), str(dme.name)],
            cwd=work,
            capture_output=True,
            text=True,
            timeout=60,
        )
        if comp.returncode != 0 or not (work / "mem_probe.dmb").exists():
            print("DM compile failed:", comp.stdout, comp.stderr, file=sys.stderr)
            return 1

        req_path = work / "mem_req.json"
        env = os.environ.copy()
        env["RUSTYOND_MEM_REQUEST"] = str(req_path)
        run = subprocess.run(
            [str(engine), str(work / "mem_probe.dmb"), "--auto", "--boot", "--serve", "200"],
            cwd=work,
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )
        combined = run.stdout + "\n" + run.stderr
        if "MEM_CHECK_DONE" not in combined:
            print("Probe did not finish:", combined[-2000:], file=sys.stderr)
            return 1

        samples: dict[str, dict] = {}
        order: list[str] = []
        cycle_overlays: dict[tuple[str, int], int] = {}
        for line in combined.splitlines():
            m = MEM_LINE_RE.match(line.strip())
            if m:
                payload = json.loads(m.group(1))
                tag = (payload.get("request") or {}).get("tag")
                if tag:
                    app = payload.get("stores", {}).get("appearances", {})
                    samples[tag] = {
                        "entries": app.get("entries"),
                        "overlay_lists": app.get("overlay_lists"),
                        "distinct_transforms": app.get("distinct_transforms"),
                        "bytes": app.get("bytes"),
                        "stored_values": app.get("stored_values"),
                    }
                    order.append(tag)
            elif line.strip().startswith("CYCLE "):
                parts = line.strip().split()
                kind = parts[1]
                step = int(parts[2].split("=")[1])
                ov = int(parts[3].split("=")[1])
                cycle_overlays[(kind, step)] = ov

        print(f"Engine: {engine}")
        print("\n=== 10 / 40 / 100 plane-change appearance-table growth ===")
        print(f"{'shape':14s} {'ov10':>5s} {'ov40':>5s} {'ov100':>6s} {'e0':>6s} {'e10':>6s} {'e40':>6s} {'e100':>6s} {'d10_40':>7s} {'d40_100':>8s}")
        cycle_report = {}
        for kind in ["basic", "nested", "emissive", "transform", "filter_tag", "color_case", "color_rows"]:
            e0 = samples[f"{kind}_0"]["entries"]
            e10 = samples[f"{kind}_10"]["entries"]
            e40 = samples[f"{kind}_40"]["entries"]
            e100 = samples[f"{kind}_100"]["entries"]
            ov10 = cycle_overlays[(kind, 10)]
            ov40 = cycle_overlays[(kind, 40)]
            ov100 = cycle_overlays[(kind, 100)]
            d1 = e40 - e10
            d2 = e100 - e40
            print(f"{kind:14s} {ov10:5d} {ov40:5d} {ov100:6d} {e0:6d} {e10:6d} {e40:6d} {e100:6d} {d1:+7d} {d2:+8d}")
            cycle_report[kind] = {
                "overlays": {"10": ov10, "40": ov40, "100": ov100},
                "entries": {"0": e0, "10": e10, "40": e40, "100": e100},
                "delta_10_40": d1,
                "delta_40_100": d2,
            }

        print("\n=== Per-check T1..T43 appearance entries ===")
        prev = samples["color_rows_100"]["entries"]
        t_report = {}
        for n in range(1, 44):
            tag = f"T{n}"
            if tag not in samples:
                continue
            cur = samples[tag]["entries"]
            delta = cur - prev
            t_report[tag] = {"entries": cur, "delta": delta, "bytes": samples[tag]["bytes"]}
            print(f"{tag:4s}: entries={cur:5d} (delta={delta:+4d}) bytes={samples[tag]['bytes']}")
            prev = cur

        if args.json_out:
            out_path = Path(args.json_out)
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(
                json.dumps({"engine": str(engine), "cycles": cycle_report, "checks": t_report}, indent=2),
                encoding="utf-8",
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
