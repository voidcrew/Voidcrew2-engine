"""Verify /image appearances carry overlays, nested overlays, underlays, dynamic icons, filters, pointers, and animated steps."""
import argparse
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tools" / "vc"))
from clientdiff import wire


def summarize_look(looks, appid, static_res, depth=0):
    if appid not in looks:
        return {"missing_look": appid}
    a = looks[appid]
    if a["icon"] in (0xffff, 0xffffffff):
        icon = "none"
    elif static_res is not None and a["icon"] >= static_res:
        icon = "dynamic"
    else:
        icon = f"static:{a['icon']}"
    out = {
        "plane": a["plane"],
        "layer": round(a["layer"], 2),
        "icon": icon,
        "pixel": a["pixel"],
        "color": a["color"],
        "af": a["appearance_flags"],
        "pointers": [
            p if isinstance(p, int) else (2 if p[1] == 0xffff else summarize_look(looks, p[1], static_res, depth + 1))
            for p in a["pointers"]
        ],
        "filters": [
            {k: v for k, v in f.items() if k not in ("id", "mask", "flags")}
            for f in (a.get("filters") or [])
        ],
    }
    if a["transform"] is not None:
        out["transform"] = [round(x, 3) for x in a["transform"]]
    if depth < 3:
        out["overlays"] = [summarize_look(looks, oid, static_res, depth + 1) for oid in a["overlays"]]
        out["underlays"] = [summarize_look(looks, uid, static_res, depth + 1) for uid in a["underlays"]]
    return out


def observe(path):
    wide = False
    static_res = None
    looks = {}
    stage = None
    acks = set()
    created = {}
    animated = {}
    removed = 0
    order_errors = []

    for line in path.open(encoding="utf-8"):
        row = json.loads(line)
        event = row.get("event")
        if event == "mark":
            stage = row["detail"]
        elif event == "server-mark":
            parts = row["detail"].split()
            if len(parts) >= 2 and parts[0] == "RD_MARK":
                acks.add(parts[1])
        elif event == "mark-timeout":
            raise ValueError(f"load-client timed out at {row['detail']}")
        if row.get("dir") != "s2c":
            continue
        typ = int(row["type"], 16)
        body = bytes.fromhex(row["hex"])
        if typ == 0x003b:
            c = wire.config(body)
            wide = bool(c["format_flags"] & 0x400)
            static_res = c["resource_count"]
        elif typ == 0x0026:
            a = wire.appearance(body, wide_verbs=wide)
            for child in a["overlays"] + a["underlays"]:
                if child != 0xffff and child not in looks:
                    order_errors.append(f"parent {a['id']} sent before child {child}")
            looks[a["id"]] = a
        elif typ == 0x0033:
            im = wire.image(body)
            summary = summarize_look(looks, im["look"], static_res)
            key = f"p{summary['plane']}_l{summary['layer']}"
            created[key] = summary
        elif typ == 0x0034:
            r = wire.R(body)
            while not r.empty():
                r.u32()
                removed += 1
        elif typ == 0x00f0:
            an = wire.animate(body)
            if an["kind"] == 13 and an["steps"]:
                steps_out = []
                for s in an["steps"]:
                    steps_out.append({
                        "frm": summarize_look(looks, s["frm"], static_res),
                        "to": summarize_look(looks, s["to"], static_res),
                    })
                layer = steps_out[-1]["to"]["layer"]
                plane = steps_out[-1]["to"]["plane"]
                animated[f"p{plane}_l{layer}"] = steps_out
    if acks != {"setup", "remove"}:
        raise ValueError(f"incomplete acknowledgements: {acks}")
    return {
        "order_errors": order_errors,
        "created": created,
        "animated_step_count": {k: len(v) for k, v in animated.items()},
        "animated_last": {k: v[-1]["to"] for k, v in animated.items()},
        "removed": removed,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stock", type=Path)
    parser.add_argument("candidate", type=Path, nargs="?")
    args = parser.parse_args()
    stock = observe(args.stock)
    if not args.candidate:
        print(json.dumps(stock, indent=2))
        return 0
    candidate = observe(args.candidate)
    failed = False
    if candidate["order_errors"]:
        print(f"order_errors: {candidate['order_errors']}")
        failed = True
    for section in ("created", "animated_last", "removed"):
        if stock[section] != candidate[section]:
            print(f"DIFF in {section}:")
            if isinstance(stock[section], dict):
                keys = sorted(set(stock[section]) | set(candidate[section]))
                for k in keys:
                    if stock[section].get(k) != candidate[section].get(k):
                        print(f"  {k}:")
                        print(f"    stock:     {json.dumps(stock[section].get(k), sort_keys=True)}")
                        print(f"    candidate: {json.dumps(candidate[section].get(k), sort_keys=True)}")
            else:
                print(f"  stock={stock[section]} candidate={candidate[section]}")
            failed = True
    print("FAIL" if failed else "PASS")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
