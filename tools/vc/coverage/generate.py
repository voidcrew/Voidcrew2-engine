"""Generate a source-evidenced BYOND coverage matrix without starting a compiler, server or client."""
import argparse
import hashlib
from pathlib import Path
import re
import subprocess
import sys

from catalog import Catalog, ROOT, dmref, load_reference, ref_id
from dm import DMIndex, include_tree, read, views
import engine
import interface
import reports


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
    for i,path in enumerate(paths):
        if i % 1500 == 0:
            print(f"Game source {i}/{len(paths)}",flush=True)
        clean,code = views(read(game/path))
        index.scan(code,path,track_decls=decls)
        if interface.CALL.search(code) or "command=" in clean:
            interface.scan(cat,clean,code,path,diagnostics=diagnostics)
        # Literal keys in mouse parameter maps, including keys outside the define list.
        for m in re.finditer(r'(?i)\b(?:modifiers|click_params|mouse_params|params2list\([^\n)]*\))\s*\[\s*"([\w-]+)"\s*\]',clean):
            if not code[m.start():m.start()+4].strip():
                continue
            n = clean.count("\n",0,m.start())+1
            row = cat.add("mouse-key:"+m[1].lower(),"mouse parameter",m[1].lower(),f"game/{path}:{n}",True)
            row.use(path,n,{"use"})
    interface.skin(cat,read(game/"interface/skin.dmf"),"interface/skin.dmf")
    print(f"Reading {len(browser)} browser source files",flush=True)
    for path in browser:
        s = read(game/path)
        if "Byond." in s or "command=" in s or "keyDownVerb" in s:
            clean,code = interface.js_views(s)
            interface.scan(cat,clean,code,path,js=True,diagnostics=diagnostics)
    metadata["diagnostics"] = diagnostics
    return decls


def bytecode(rows,dmb,decls,metadata):
    print("Counting instructions in the supplied game binary",flush=True)
    ids = ",".join("0x"+r.id.split(":")[1] for r in rows.values())
    result = subprocess.run([sys.executable,"-B",str(ROOT/"tools/scripts/dmb_opcodes.py"),str(dmb),"--only",ids],capture_output=True,text=True,errors="replace",check=True)
    lines = result.stdout.splitlines()
    metadata["dmb_summary"] = lines[0]
    with dmb.open("rb") as stream:
        metadata["dmb_hash"] = hashlib.file_digest(stream,"sha256").hexdigest()
    row = None
    unresolved = []
    for s in lines[1:]:
        m = re.match(r"0x([\da-f]+) (\w+) count=(\d+)",s)
        if m:
            row = rows[m[2].lower()]
            row.count = int(m[3])
            unresolved = []
        elif row and len(row.examples)<2:
            proc = s.strip()
            name = re.sub(r"/(?:proc|verb)/","/",proc.lower()).strip("/")
            loc = decls.get(name) or decls.get("/"+name)
            if loc and loc not in row.examples:
                row.examples.append(loc)
            elif proc not in unresolved:
                unresolved.append(proc)
        if row and row.count and not row.examples and unresolved:
            row.origin = row.origin.split(" | DMB ")[0]+" | DMB "+unresolved[0]


def tests(cat,index,symbols):
    print("Indexing differential and live fixtures and Rust unit-test bodies",flush=True)
    for root,kind in [("tests/probes_diff","diff"),("tests/live","live")]:
        paths = git(ROOT,"ls-files","-z",root).split("\0")
        for path in paths:
            if not path.endswith((".dm",".dme")) or "/_shared/" in path:
                continue
            clean,code = views(read(ROOT/path))
            index.scan(code,path,kind)
            interface.scan(cat,clean,code,path,test=kind)
    unit_map = {
        "sound_play":["/proc/sound"],"winset":["/proc/winset"],"winget_query":["/proc/winget"],
        "browse_rsc":["/proc/browse_rsc"],"winclone":["/proc/winclone"],"winshow":["/proc/winshow"],
        "client_timing_body":["/client/var/fps","/client/var/tick_lag"],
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
            for fn in re.findall(r"\b(\w+)\(",s):
                for key in unit_map.get(fn,()):
                    if ref_id(key) in cat:
                        cat[ref_id(key)].test(rel,num,"unit",current[1])
            if s==current[0]+"}":
                current = None


def observations(cat):
    head = {
        "ref:/client/var/screen":(engine.PICTURE,r"fn hud\("),"ref:/client/var/eye":(engine.PICTURE,'\"explicit_eye\"'),
        "ref:/atom/movable/var/screen_loc":(engine.PICTURE,'\"screen_loc\"'),
        "ref:/proc/winget":(engine.LOAD,"fn winget_value"),"ref:/proc/winexists":(engine.LOAD,"fn winget_value"),
        "ref:/proc/winset":(engine.LOAD,'strip_prefix\("splitter="'),"ref:/proc/browse":(engine.LOAD,'self.window_event\('),
        "ref:/proc/output":(engine.LOAD,'control == b"rdpicture"'),
        "ref:/{skin}/param/splitter":(engine.LOAD,'strip_prefix\("splitter="'),
        "ref:/client/proc/topic":(engine.LOAD,"fn topic\("),
    }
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


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--game",required=True,type=Path)
    ap.add_argument("--out",required=True,type=Path)
    ap.add_argument("--ref",default=dmref.DEFAULT,type=Path)
    ap.add_argument("--dmb",type=Path,help="Existing 516 wide-id game binary for instruction counts")
    args = ap.parse_args()
    game,out = args.game.resolve(),args.out.resolve()
    out.mkdir(parents=True,exist_ok=True)
    meta = {"engine_head":git(ROOT,"rev-parse","HEAD"),"game_head":git(game,"rev-parse","HEAD"),"game_status":git(game,"status","--short","--branch"),
            "engine_status":git(ROOT,"status","--short","--branch"),"game":game,"out":out,"ref":args.ref.resolve(),"dmb":args.dmb.resolve() if args.dmb else None}
    cat = Catalog()
    meta["anchors"] = load_reference(cat,args.ref)
    ops = engine.opcodes(cat)
    symbols = engine.network(cat)
    engine.reviewed(cat)
    index = DMIndex(cat)
    decls = run_dm(cat,index,game,meta)
    if args.dmb:
        bytecode(ops,args.dmb,decls,meta)
    tests(cat,index,symbols)
    observations(cat)
    reports.write(cat,meta)
    print(f"Wrote {len(cat)} rows to {out}",flush=True)


if __name__ == "__main__":
    main()
