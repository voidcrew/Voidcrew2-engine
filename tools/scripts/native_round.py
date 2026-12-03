"""Join native VM-thread samples to the benchmark's own world-time tick readings.

python tools/scripts/native_round.py stacks.tsv symbols.json summary.json rankings.json
Symbolize with native_symbols.py first. Includes inlined frames, recursion counted once.
"""
import argparse
from collections import Counter
from functools import lru_cache
import json
from pathlib import Path
import re
import statistics

CATEGORIES = (
    "Idle / timer wait", "Instruction dispatch and operands", "Reference counting",
    "Collector", "Allocation / free", "Hashing / lookup", "List operations",
    "String operations", "View / range", "Locate / spatial lookup", "Pathfinding",
    "Native built-ins (other)", "Bridge / foreign calls", "Map / scene",
    "Scheduler", "Other engine / library", "Unattributed",
)

def display(raw):
    name = re.sub(r" \(\.llvm\.[^)]+\)$|::h[0-9a-f]{16}(?= |$)", "", raw)
    for code, ch in (("LT","<"),("GT",">"),("u20"," "),("RF","&"),("C",","),
                     ("u7b","{"),("u7d","}"),("SP","@"),("BP","*"),("u27","'")):
        name = name.replace("$"+code+"$",ch)
    name = re.sub(r"_?<impl (?:byond_dmb\.\.)?(?:runtime\.\.)?state\.\.Vm(?:<[^>]*>)?>::", "Vm::", name)
    return name

def role(name, location):
    """Return the first recognizable owner, from the leaf towards its callers."""
    n = name.lower()
    source = location.lower().replace("\\", "/").split(".rs:")[0].rsplit("/", 1)[-1]
    if "::sleep" in n and ("std::" in n or "thread" in n): return "Idle / timer wait"
    if "net::server" in n and re.search(r"server\.rs:5770:", location): return "Idle / timer wait"
    if "::refcount::" in n:
        if "::ordinary_list" in n or "::list_has_mutation_protocol" in n:
            return "List operations"
        if "::guard_dirty" in n:
            return "Reference counting"
        if any(x in n for x in ("collect_", "collector_del", "tick_roots", "transient_roots", "root_value",
                "frame_inventory", "guard_", "guard::", "settle_", "views_hold", "run_released_finalizers",
                "check_gc_candidate", "scan_query_roots", "released_finalizer", "root_source")):
            return "Collector"
        return "Reference counting"
    if any(x in n for x in ("mi_malloc", "mi_free", "mi_heap", "_mi_", "mi_page", "mi_arena", "mi_bitmap",
                             "__rust_alloc", "__rust_dealloc", "alloc::alloc::", "alloc::raw_vec::")):
        return "Allocation / free"
    if any(x in n for x in ("hashbrown", "::hash::", "hasher", "siphash", "hashmap", "hashtable",
                             "field_sites::", "field_slot", "class_method", "class_static_slot",
                             "heap::fields::", "object_field_from", "class_default_value", "is_plain_field")):
        return "Hashing / lookup"
    if source == "vision" or any(x in n for x in ("::vision::", "view_or_range", "enumerate_view",
                                                   "visible_turfs", "::range_items", "::view_items")): return "View / range"
    if any(x in n for x in ("::pathfinder", "::level_path", "::pathing", "find_path", "astar")): return "Pathfinding"
    if any(x in n for x in ("::locate", "::loc_index", "::tile_at", "::turf_at")): return "Locate / spatial lookup"
    if any(x in n for x in ("::lists::", "::assoc::", "::list_", "::push_list", "::dmlist")): return "List operations"
    if any(x in n for x in ("runtime::text", "::string", "::str::", "intern_string", "::alloc_string", "::string_of")):
        return "String operations"
    if any(x in n for x in ("::bridge::", "::byondapi::", "rust_g64.dll", "::call_ext",
                             "::runtime::native::call", "call_native_library")):
        return "Bridge / foreign calls"
    if any(x in n for x in ("::map_tick", "::wire::", "::scene", "::spatial::", "::appearance", "::grid::",
                             "::tiles::", "::movement", "::lighting", "::map::", "::icon", "::tile_")):
        return "Map / scene"
    if any(x in n for x in ("::builtins", "::native::", "::regex::", "::arith::", "::pure::")):
        return "Native built-ins (other)"
    if any(x in n for x in ("::file_bytes", "::file2text", "::fcopy", "::text2file")):
        return "Native built-ins (other)"
    if source in ("execute", "dispatch", "predecode") or any(x in n for x in (
        "::execute::", "::dispatch::", "::predecode::", "::exec_ctx::", "::exec_body<", "::exec_slice",
    )):
        return "Instruction dispatch and operands"
    if any(x in n for x in ("::scheduler::", "::task_queue::", "::ticker::")): return "Scheduler"
    return None

def gc_phase(name):
    n=name.lower()
    if "::refcount::" not in n: return None
    if any(x in n for x in ("root", "inventory", "views_hold", "view_holds")): return "Root inventory / reachability"
    if any(x in n for x in ("guard_", "check_gc_candidate")): return "Release guard"
    if any(x in n for x in ("finaliz", "collector_del")): return "Finalizers"
    if "collect_tick" in n: return "Tick candidate processing"
    if "settle_" in n or "collect_query" in n: return "Query / small-world settling"
    return None

class Bin:
    def __init__(self):
        self.counts = {k:Counter() for k in ("self","inclusive","engine_self","engine_inclusive",
                                              "category_self","category_inclusive","collector_phase")}
        self.times = []
        self.pauses = []
        self.ticks = Counter()
        self.capped = 0
        self.no_engine = 0

    def summary(self):
        n=len(self.times)
        assert n and len(self.pauses)==n
        return dict(samples=n, distinct_ticks=len(self.ticks), min_samples_per_tick=min(self.ticks.values()),
                    max_samples_per_tick=max(self.ticks.values()), capped=self.capped, no_engine=self.no_engine,
                    suspended_ms=sum(self.pauses)/1000, mean_pause_us=statistics.mean(self.pauses),
                    p95_pause_us=sorted(self.pauses)[(n*95-1)//100],
                    **{k:dict(v.most_common()) for k,v in self.counts.items()})

def reduce(trace, syms, game):
    tick_rows=game["ticks"]
    tick_use={r["wt"]:r["tu"] for r in tick_rows}
    assert len(tick_use)==len(tick_rows) and set(r["stage"] for r in tick_rows)=={"loaded"}
    bins={k:Bin() for k in ("calm","busy","init")}
    @lru_cache(maxsize=None)
    def entries(pc):
        records=syms.get(f"{pc:x}", [["unknown module",""]])
        return [(display(n),role(display(n),loc),gc_phase(display(n))) for n,loc in records]
    wt=None
    init=False
    current=None
    errors=Counter()
    with trace.open(encoding="utf8") as f:
        for line in f:
            tag,*cols=line.rstrip().split("\t")
            if tag=="T":
                wt=float(cols[0]); init=bool(int(cols[1]))
            elif tag=="S":
                key="init" if init else ("busy" if tick_use[wt]>60 else "calm") if wt in tick_use else None
                current=bins.get(key)
                if current is None: continue
                pcs=cols[2:]
                s=current
                s.ticks[wt]+=1
                s.times.append(float(cols[0]))
                s.capped+=len(pcs)==64
                frames=[row for i,pc in enumerate(pcs) for row in entries(int(pc,16)-int(i>0))]
                names=[n for n,_,_ in frames]
                # A std generic instantiated with the VM closure is still a library function.
                engine=[n for n in names if n.startswith("byond_dmb::")]
                if not engine: s.no_engine+=1
                roles=[r for _,r,_ in frames if r]
                # Generic OS/stdlib leaves inherit their closest recognizable owner.
                category=roles[0] if roles else "Other engine / library" if engine else "Unattributed"
                counts=s.counts
                counts["self"][names[0]]+=1
                counts["inclusive"].update(set(names))
                if names[0] in engine: counts["engine_self"][names[0]]+=1
                counts["engine_inclusive"].update(set(engine))
                counts["category_self"][category]+=1
                counts["category_inclusive"].update(set([category,*roles]))
                if "Collector" in roles:
                    phase=next((p for _,_,p in frames if p),"Other collector")
                    counts["collector_phase"][phase]+=1
            elif tag=="P" and current is not None:
                current.pauses.append(float(cols[0]))
            elif tag=="E":
                errors[str(wt)]+=1
    missing=set(tick_use)-bins["calm"].ticks.keys()-bins["busy"].ticks.keys()
    if missing: raise ValueError(f"{len(missing)} loaded ticks had no samples")
    loaded_times=sorted(bins["calm"].times+bins["busy"].times)
    hz=lambda ts: (len(ts)-1)/(ts[-1]-ts[0])
    return dict(loaded_hz=hz(loaded_times),init_hz=hz(bins["init"].times),errors=dict(errors),
                categories=CATEGORIES,windows={k:b.summary() for k,b in bins.items()})

if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    for key in ("trace","symbols","summary","output"):
        parser.add_argument(key,type=Path)
    args=parser.parse_args()
    result=reduce(args.trace,json.loads(args.symbols.read_text()),json.loads(args.summary.read_text("utf-8-sig")))
    args.output.write_text(json.dumps(result,indent=2)+"\n",encoding="utf8")
