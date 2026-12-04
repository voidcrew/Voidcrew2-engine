"""Generate a source-evidenced BYOND coverage matrix without starting a compiler, server or client."""
import argparse
import csv
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory

from catalog import Catalog, ROOT, dmref, load_reference, ref_id
from dm import DMIndex, include_tree, read, views
import engine
import interface
import reports
import fixture_code
import surface


def git(root,*args):
    return subprocess.check_output(["git","-C",str(root),*args]).decode("utf8").rstrip("\n")


def game_inputs(game):
    paths,missing = include_tree(game)
    browser = git(game,"ls-files","-z","tgui/packages").split("\0")
    browser = [p for p in browser if p.endswith((".js",".jsx",".ts",".tsx",".html")) and not any(s in p for s in (".min.",".stories.","/node_modules/","/__tests__/"))]
    return paths,browser,missing


def run_dm(cat,index,game,metadata):
    paths,browser,missing = game_inputs(game)
    metadata["missing"] = missing
    metadata["dm_files"] = len(paths)
    metadata["browser_files"] = len(browser)
    clickpath = "code/__DEFINES/_click.dm"
    controls = interface.skin(cat,read(game/"interface/skin.dmf"),"interface/skin.dmf")
    for num,s in enumerate(read(game/clickpath).splitlines(),1):
        m = re.match(r'^#define (\w+) "([\w-]+)"',s)
        if m:
            row = cat.add("mouse-key:"+m[2],"mouse parameter",m[2],f"game/{clickpath}:{num}",True)
            index.click_keys[m[1].lower()] = row.id
    print(f"Resolving declarations from {len(paths)} included DM/DME files",flush=True)
    for path in paths:
        text = read(game/path)
        if "var/" in text:
            _,code = views(text)
            index.collect_fields(code,path)
    index.prepare()
    decls = {}
    diagnostics = []
    lengths = {}
    verbs = {}
    for i,path in enumerate(paths):
        if i % 1500 == 0:
            print(f"Game source {i}/{len(paths)}",flush=True)
        clean,code = views(read(game/path))
        lengths[path] = 1+code.count("\n")
        if "/verb/" in code or "set name" in code:
            for match in re.finditer(r"(?m)^/[\w/]+/verb/(\w+)\s*\(",code):
                start = match.start()
                end = re.search(r"(?m)^/\w",code[match.end():])
                end = match.end()+end.start() if end else len(code)
                display = re.search(r'(?m)^\s*set name\s*=\s*"([^"\n]+)"',clean[match.end():end])
                name = display[1].replace(" ","-") if display else match[1].replace("_","-")
                verbs.setdefault(name.lower(),f"game/{path}:{code.count(chr(10),0,start)+1}")
        index.scan(code,path,track_decls=decls,clean=clean)
        if interface.CALL.search(code) or "command=" in clean:
            interface.scan(cat,clean,code,path,diagnostics=diagnostics,controls=controls)
        # Literal keys in mouse parameter maps, including keys outside the define list.
        for m in re.finditer(r'(?i)\b(?:modifiers|click_params|mouse_params|params2list\([^\n)]*\))\s*\[\s*"([\w-]+)"\s*\](?!\s*=(?!=))',clean):
            if not code[m.start():m.start()+4].strip():
                continue
            n = clean.count("\n",0,m.start())+1
            row = cat.add("mouse-key:"+m[1].lower(),"mouse parameter",m[1].lower(),f"game/{path}:{n}",True)
            row.use(path,n,{"use"})
    print(f"Reading {len(browser)} browser source files",flush=True)
    for path in browser:
        s = read(game/path)
        if "Byond." in s or "command=" in s or "keyDownVerb" in s:
            clean,code = interface.js_views(s)
            interface.scan(cat,clean,code,path,js=True,diagnostics=diagnostics,controls=controls)
    for key,location in verbs.items():
        if "command:"+key in cat:
            row = cat["command:"+key]
            engine.assign(row,"implemented",[engine.locate(engine.MAIN,r'Command::Verb\(verb\) => dispatch_verbs'),location],
                          "The game defines this verb and the server dispatches incoming verb invocations. Rendering and keyboard bindings are separate behaviours.")
    metadata["verb_count"] = len(verbs)
    metadata["diagnostics"] = diagnostics
    return decls,lengths


class InstructionWords:
    """Expose the offset of the instruction just yielded by dmb_opcodes.walk.

    The shared walker reads the opcode and yields before reading any operand.
    Tracking that one access lets us join its result to DbgFile/DbgLine without
    maintaining a second table of instruction lengths.
    """
    def __init__(self,words):
        self.words = words
        self.offset = 0

    def __getitem__(self,index):
        self.offset = index
        return self.words[index]

    def __len__(self):
        return len(self.words)


def bytecode(rows,dmb,decls,lengths,metadata):
    print("Counting instructions in the supplied game binary",flush=True)
    data = dmb.read_bytes()
    metadata["dmb_hash"] = hashlib.sha256(data).hexdigest()
    table = fixture_code.load_opcodes()
    by_number = {int(r.id.split(":")[1],16):r for r in rows.values()}
    files = {op:set() for op in by_number}
    unmatched = {}
    for row in rows.values():
        row.binary_sites = 0
    procs = incomplete = 0
    for proc,words,strings in fixture_code.proc_words(data):
        procs += 1
        name = re.sub(r"/(?:proc|verb)/","/",proc.lower()).strip("/")
        loc = decls.get(name) or decls.get("/"+name)
        path,line = "",0
        if loc:
            path,n = loc.removeprefix("game/").rsplit(":",1)
            line = int(n)
        tracked = InstructionWords(words)
        try:
            for op,known in fixture_code.walk(tracked,table):
                if not known:
                    incomplete += 1
                    break
                offset = tracked.offset
                if words[offset]!=op:
                    raise ValueError("Opcode walker no longer exposes an instruction boundary")
                if op==0x84:
                    path = strings[words[offset+1]].replace("\\","/")
                    line = words[offset+3] if words[offset+2:offset+3]==(0x85,) else 1
                elif op==0x85:
                    line = words[offset+1]
                row = by_number[op]
                row.binary_sites += 1
                if 0<line<=lengths.get(path,0):
                    row.count = (row.count or 0)+1
                    new_file = path not in files[op]
                    files[op].add(path)
                    if len(row.examples)<2 or new_file and len(files[op])==2:
                        loc = f"game/{path}:{line}"
                        if loc not in row.examples:
                            if len(row.examples)==2:
                                row.examples[1] = loc
                            else:
                                row.examples.append(loc)
                elif op not in unmatched:
                    unmatched[op] = proc
        except (IndexError,KeyError):
            incomplete += 1
    for op,row in by_number.items():
        row.files=len(files[op])
        if row.binary_sites==0 and not incomplete:
            row.count=0
        elif not row.examples and op in unmatched:
            row.origin += " | DMB "+unmatched[op]
            row.reason += " Compiled body has no resolved game source line."
    metadata["dmb_summary"] = f"{procs:,} proc bodies walked, {incomplete} incomplete"


def tests(cat,index,symbols):
    print("Indexing differential and live fixtures and Rust unit-test bodies",flush=True)
    for root,kind in [("tests/probes_diff","diff"),("tests/world_lifecycle","diff"),("tests/live","live")]:
        paths = git(ROOT,"ls-files","-z",root).split("\0")
        packs = {}
        for path in paths:
            if path.endswith((".dm",".dme")) and "/_shared/" not in path and "/_coverage/" not in path:
                pack = path if Path(path).parent.as_posix()==root else Path(path).parent.as_posix()
                packs.setdefault(pack,[]).append(path)
        # Probe type declarations belong to the fixture, independently of game fields.
        builtin = Catalog((k,r) for k,r in cat.items() if r.category!="game-defined client var")
        for files in packs.values():
            fixture = DMIndex(builtin)
            sources = []
            for path in files:
                clean,code = views(read(ROOT/path))
                fixture.collect_fields(code,path,game=False)
                sources.append((path,clean,code))
            fixture.prepare()
            for path,clean,code in sources:
                fixture.scan(code,path,kind,clean=clean)
                interface.scan(cat,clean,code,path,test=kind)
            fixture.member.cache_clear()
            fixture.field.cache_clear()
    unit_map = {
        "sound_play":["/proc/sound"],"winset":["/proc/winset"],"winget_query":["/proc/winget"],
        "browse_rsc":["/proc/browse_rsc"],"winclone":["/proc/winclone"],"winshow":["/proc/winshow"],
        "world_config_carries_show_verb_panel":["/client/var/show_verb_panel"],
        "world_config_carries_default_verb_category":["/client/var/default_verb_category"],
        "output_text":["/operator/%3c%3c/output"],"measure_text_query":["/client/proc/MeasureText"],
    }
    for path in sorted((ROOT/"src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        pending = False
        current = None
        for num,s in enumerate(engine.lines(rel),1):
            if s.strip()=="#[test]":
                pending = True
            if pending and s.strip().startswith("#[ignore"):
                pending = False
            if pending and (m:=re.match(r"(\s*)fn (\w+)\(",s)):
                current = (m[1],m[2])
                pending = False
            if not current or s.lstrip().startswith("//"):
                continue
            for sym in re.findall(r"\b[SC]2[SC]_\w+\b",s):
                if sym in symbols:
                    symbols[sym].test(rel,num,"unit",current[1])
            if "assert" in s and "params" in s:
                for key in re.findall(r'(?:[";])([\w-]+)=',s):
                    if "mouse-key:"+key in cat:
                        cat["mouse-key:"+key].test(rel,num,"unit",current[1])
            for fn in re.findall(r"\b(\w+)\(",s):
                for key in unit_map.get(fn,()):
                    if ref_id(key) in cat:
                        cat[ref_id(key)].test(rel,num,"unit (wire payload)",current[1])
            timing = re.search(r'client_timing_body\("(fps|tick_lag)"',s)
            if timing:
                cat[ref_id("/client/var/"+timing[1])].test(rel,num,"unit",current[1])
            if s==current[0]+"}":
                current = None


def observations(cat):
    head = {
        "interaction:level-hud":(engine.PICTURE,r"fn hud\("),
        "wire:s2c/003e":(engine.PICTURE,r"BOUNDS =>"),"wire:c2s/0001":(engine.LOAD,r'encode_frame\(C2S_HANDSHAKE,'),
        "wire:c2s/0002":(engine.LOAD,r'\.queue\(C2S_INPUT,'),
        "ref:/client/var/screen":(engine.PICTURE,r"fn hud\("),"ref:/client/var/eye":(engine.PICTURE,'\"explicit_eye\"'),
        "ref:/atom/movable/var/screen_loc":(engine.PICTURE,'\"screen_loc\"'),
        "ref:/proc/winget":(engine.LOAD,"fn winget_value"),"ref:/proc/winexists":(engine.LOAD,"fn winget_value"),
        "ref:/proc/winset":(engine.LOAD,r'strip_prefix\("splitter="'),"ref:/proc/browse":(engine.LOAD,r'self.window_event\('),
        "ref:/proc/output":(engine.LOAD,'control == b"rdpicture"'),
        "ref:/{skin}/param/splitter":(engine.LOAD,r'strip_prefix\("splitter="'),
        "ref:/client/proc/topic":(engine.LOAD,r"fn topic\("),
    }
    for key in ("left","button","icon-x","icon-y"):
        head["mouse-key:"+key]=(engine.LOAD,r'\.cstr\("left=1;button=left;icon-x=16;icon-y=16"')
    for leaf in ("name","icon","icon_state","dir","invisibility","overlays"):
        head["ref:/atom/var/"+leaf] = (engine.PICTURE,'"'+leaf+'"')
    for row in cat.values():
        if row.category.startswith("network"):
            pat = re.escape(row.label)
            for path in [engine.PICTURE,engine.LOAD]:
                match = engine.locate(path,rf"^\s*{pat}(?:\s*\|.*)? =>|if typ == {pat}\b|\.send\(\s*{pat}\b|\.queue\(\s*{pat}\b")
                if match:
                    head[row.id] = (path,rf"^\s*{pat}(?:\s*\|.*)? =>|if typ == {pat}\b|\.send\(\s*{pat}\b|\.queue\(\s*{pat}\b")
                    break
        if row.id in head:
            path,pat = head[row.id]
            evidence = engine.locate(path,pat)
            if evidence:
                row.client = "yes"
                row.observer = "headless (wire/model); DreamSeeker for presentation"
                row.observer_ref = evidence
        if row.client == "yes" and not row.observer_ref:
            row.observer_ref = engine.locate(engine.LOAD,"let picture_frame =") + " | " + engine.locate(engine.PICTURE,"fn handles")
        if row.category=="network s2c" and not row.observer.startswith("headless"):
            row.observer="headless frame id/length only; DreamSeeker for effect"
            row.observer_ref=engine.locate(engine.LOAD,r'stats.rx.frame\(')


def apply_client_parity(cat, path):
    data = json.loads(path.read_bytes())
    checks = data["checks"]
    if not data.get("desktop") or not checks.get("same_fixture") or not checks.get("observer_complete"):
        raise ValueError("client parity requires a native receipt compared against the same stock fixture")
    groups = [
        (("particle_attach_edit_extended_clear","native_particle_lifetime"), ["/atom/movable/var/particles"]),
        (("compiled_file_and_sound_offers","clear_winset_dir"), ["/proc/browse","/proc/output"]),
        (("clear_winset_dir","winset_title"), ["/proc/winset"]),
        (("cloned_window","clone_show_wire","later_cloned_window"), ["/proc/winclone","/proc/winshow"]),
        (("drop_appearance","drop_rebind"), ["/atom/var/mouse_drop_zone"]),
        (("clear_winset_dir",), ["/client/var/dir"]),
        (("color_appearance_and_bind","color_view_refresh"), ["/client/var/color"]),
        (("local_vars","world_status"), ["/world/var/status","/world/var/hub","/world/var/hub_password","/world/var/game_state"]),
        (("http_while_world_runs","http_failure","loopback_topic"), ["/world/proc/Export"]),
        (("compiled_file_and_sound_offers","sound_preloaded"), ["/client/proc/Export"]),
    ]
    for required, paths in groups:
        if not all(checks.get(key) is True for key in required):
            continue
        for feature in paths:
            row = cat[ref_id(feature)]
            row.observer = "native fixture application receiver and DM readback"
            row.reason += " Current native fixture passed " + ", ".join(required) + "."
            row.observer_ref = f"{path} ({', '.join(required)})"
            line = int(engine.locate("tests/live/check_client_parity.py","def checks").rsplit(":",1)[1])
            row.test("tests/live/check_client_parity.py",line,"native parity",", ".join(required))


def apply_fixture_results(cat, results_path, metadata):
    data = json.loads(results_path.read_text(encoding="utf-8"))
    metadata["fixture_results"] = {
        "path": str(results_path),
        "engine_name": data.get("engine_name", ""),
        "engine_sha256": data.get("engine_sha256", ""),
        "byond_version": data.get("byond_version", ""),
        "totals": data.get("totals", {}),
        "probes": len(data.get("probes", [])),
        "rows_covered": len(data.get("by_row", {})),
    }
    for row_id, entry in data.get("by_row", {}).items():
        row = cat.get(row_id)
        if not row:
            continue
        for item in entry.get("pass", []):
            row.tested_pass += 1
            row.test(item["file"], int(item["line"]), "diff PASS", f"{item['probe']}.{item['check']}")
        fail_notes = []
        for item in entry.get("fail", []):
            row.tested_fail += 1
            kind = f"diff {item['status']}"
            row.test(item["file"], int(item["line"]), kind, f"{item['probe']}.{item['check']}")
            detail = f"{item['probe']}.{item['check']}"
            if item.get("note"):
                detail += f" ({item['note']})"
            elif item.get("diag"):
                detail += f" ({item['diag'][:90]})"
            fail_notes.append(detail)
        if fail_notes:
            if row.status in ("", "implemented"):
                row.status = "partial"
                if not row.engine:
                    first = entry["fail"][0]
                    row.engine = f"{first['file']}:{first['line']}"
            summary = "; ".join(fail_notes[:3])
            row.reason = (row.reason + " " if row.reason else "") + f"Differential FAIL against stock DD on {data['engine_name']}: {summary}."
        elif entry.get("pass"):
            checks = ", ".join(f"{i['probe']}.{i['check']}" for i in entry["pass"][:4])
            row.reason = (row.reason + " " if row.reason else "") + f"Differential PASS vs stock DD: {checks}."


def load_baseline(path):
    with path.open(encoding="utf-8", newline="") as f:
        return {r["id"]: r for r in csv.DictReader(f, delimiter="\t")}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--game",required=True,type=Path)
    ap.add_argument("--out",required=True,type=Path)
    ap.add_argument("--ref",default=dmref.DEFAULT,type=Path)
    ap.add_argument("--dmb",type=Path,help="Existing 516 wide-id game binary for instruction counts")
    ap.add_argument("--fixture-cache",type=Path,default=ROOT/"tests/probes_diff",help="Optional existing probes_diff tree containing source-matched compiled fixtures")
    ap.add_argument("--fixture-results",type=Path,default=None,help="JSON output from run_fixtures.py with per-row PASS/FAIL verdicts")
    ap.add_argument("--client-parity",type=Path,help="Native client_parity receipt compared against the stock fixture")
    ap.add_argument("--run-fixtures",action="store_true",help="Run bulk differential fixtures via run_fixtures.py before generating reports")
    ap.add_argument("--engine",type=Path,default=None,help="Path to byond-dmb.exe (required with --run-fixtures)")
    ap.add_argument("--port-base",type=int,default=29920,help="Base loopback port for dd.exe when --run-fixtures is set")
    ap.add_argument("--work-dir",type=Path,default=None,help="Optional scratch parent dir for --run-fixtures")
    ap.add_argument("--baseline",type=Path,default=None,help="Optional prior matrix.tsv (e.g. wp179/matrix.tsv) for before/after and new-gaps comparison")
    args = ap.parse_args()
    game,out = args.game.resolve(),args.out.resolve()
    out.mkdir(parents=True,exist_ok=True)
    results_path = args.fixture_results.resolve() if args.fixture_results else None
    if args.run_fixtures:
        if not args.engine:
            ap.error("--run-fixtures requires --engine")
        results_path = out / "fixture_results.json"
        cmd = [
            sys.executable, "-B", str(Path(__file__).resolve().parent / "run_fixtures.py"),
            "--engine", str(args.engine.resolve()),
            "--out", str(results_path),
            "--port-base", str(args.port_base),
        ]
        if args.work_dir:
            cmd += ["--work-dir", str(args.work_dir.resolve())]
        subprocess.check_call(cmd)
    meta = {"engine_head":git(ROOT,"rev-parse","HEAD"),"game_head":git(game,"rev-parse","HEAD"),"game_status":git(game,"status","--short","--branch"),
            "engine_status":git(ROOT,"status","--short","--branch"),"game":game,"out":out,"ref":args.ref.resolve(),
            "dmb":args.dmb.resolve() if args.dmb else None,"cache":args.fixture_cache.resolve(),
            "engine_bin":args.engine.resolve() if args.engine else None,
            "baseline_path":args.baseline.resolve() if args.baseline else None,
            "baseline":load_baseline(args.baseline.resolve()) if args.baseline else None,
            "results_path":results_path}
    cat = Catalog()
    meta["anchors"] = load_reference(cat,args.ref)
    ops = engine.opcodes(cat)
    symbols = engine.network(cat)
    engine.reviewed(cat)
    index = DMIndex(cat)
    decls,lengths = run_dm(cat,index,game,meta)
    if args.dmb:
        bytecode(ops,args.dmb,decls,lengths,meta)
    tests(cat,index,symbols)
    meta["packs"],meta["skipped_packs"] = fixture_code.index_fixtures(cat,meta["cache"])
    surface.enrich(cat,game)
    if results_path and results_path.is_file():
        apply_fixture_results(cat,results_path,meta)
    observations(cat)
    if args.client_parity:
        meta["parity_receipt"] = args.client_parity.resolve()
        apply_client_parity(cat, meta["parity_receipt"])
    # Publish only after the complete set passes validation. Restore the old set
    # if a reader on Windows has one of the later destinations open for writing.
    with TemporaryDirectory(prefix=".coverage-",dir=out) as tmp:
        stage=Path(tmp)
        reports.write(cat,meta,stage)
        previous={}
        replaced=[]
        try:
            for name in ("matrix.tsv","gaps.md","report.md"):
                dest=out/name
                if dest.exists():
                    previous[dest]=dest.read_bytes()
                (stage/name).replace(dest)
                replaced.append(dest)
        except OSError:
            for dest in reversed(replaced):
                if dest in previous:
                    dest.write_bytes(previous[dest])
                else:
                    dest.unlink()
            raise
    print(f"Wrote {len(cat)} rows to {out}",flush=True)


if __name__ == "__main__":
    main()
