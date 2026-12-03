"""Skin elements, native and browser interface invocations and their argument forms."""
from bisect import bisect_right
from collections import defaultdict
import hashlib
import re

from catalog import command_row, ref_id, skin_param

API = "winset winget winexists winshow winclone browse browse_rsc output link ftp run send_link".split()
CALL = re.compile(r"(?i)\b(" + "|".join(API) + r")\s*\(")
JS_CALL = re.compile(r"\bByond\.(command|winset|winget|winexists|winshow|winclone)\s*\(", re.I)
COMMAND = re.compile(r"""(?i)\bcommand\s*=\s*(?:\\?["'])?([.\w][\w.-]*)""")
JS_LEX = re.compile(r'''//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`''', re.S)


def js_views(text):
    code = list(text)
    clean = list(text)
    for m in JS_LEX.finditer(text):
        masked = re.sub("[^\n]"," ",m[0])
        code[m.start():m.end()] = masked
        if m[0].startswith("/"):
            clean[m.start():m.end()] = masked
    return "".join(clean), "".join(code)


def arguments(clean, code, pos):
    depth = 0
    args = []
    start = pos
    for m in re.finditer(r"[()\[\]{},]",code[pos:pos+65536]):
        t = m[0]
        end = pos + m.start()
        if t in "([{":
            depth += 1
        elif t == ")" and not depth:
            tail = clean[start:end].strip()
            if tail:
                args.append(tail)
            return args if any(args) else []
        elif t in ")]}":
            depth -= 1
        elif not depth:
            args.append(clean[start:end].strip())
            start = end+1
    return None


def skin(catalog, text, path):
    group = parent = ""
    unnamed = 0
    controls = defaultdict(set)
    for num,line in enumerate(text.splitlines(),1):
        part = line.strip()
        loc = f"game/{path}:{num}"
        header = re.fullmatch(r'(window|menu|macro) "([^"]+)"',part)
        elem = re.fullmatch(r'elem(?: "([^"]*)")?',part)
        setting = re.match(r'^([\w-]+)\s*=\s*(.*)$',part)
        if header:
            group,parent = header.groups()
            unnamed = 0
            catalog.add(f"skin:{group}/{parent}", "skin group", f"{group} {parent}",loc,True).use(path,num,{"use"})
            controls[parent.lower()].add(f"skin:{group}/{parent}")
        elif elem:
            name = elem[1]
            if not name:
                unnamed += 1
                name = f"@{unnamed}"
            elem_id = f"skin:{group}/{parent}/{name}"
            catalog.add(elem_id, "skin macro" if group=="macro" else "skin element", f"{parent} / {name}",loc,True).use(path,num,{"use"})
            controls[f"{parent}.{name}".lower()].add(elem_id)
            if name != parent:
                controls[name.lower()].add(elem_id)
            if group == "macro" and name.startswith("."):
                command_row(catalog,name.split()[0],loc).use(path,num,{"use"})
        elif setting:
            prop,value = setting.groups()
            value = value.strip('"')
            skin_param(catalog,prop,loc).use(path,num,{"use"})
            if prop == "type":
                key = ref_id("/{skin}/control/"+value)
                row = catalog.get(key) or catalog.add("skin-type:"+value.lower(),"skin control type",value,loc,True)
                row.use(path,num,{"use"})
            elif (prop == "command" or prop.startswith("on-")) and value:
                command_row(catalog,value.split()[0],loc).use(path,num,{"use"})
                digest = hashlib.sha256(value.encode()).hexdigest()[:20]
                catalog.add("skin-command:"+digest,"skin command form",value,loc,True).use(path,num,{"use"})
                for verb in re.findall(r'input\.command=\\*"!([\w-]+)',value):
                    command_row(catalog,verb,loc).use(path,num,{"use"})
                if value.startswith(".winset"):
                    for key in re.findall(r"([\w-]+)=",value):
                        skin_param(catalog,key,loc).use(path,num,{"use"})
            elif prop == "saved-params":
                for key in filter(None,value.split(";")):
                    skin_param(catalog,key,loc).use(path,num,{"use"})
    return {name:next(iter(ids)) for name,ids in controls.items() if len(ids)==1}


def scan(catalog, clean, code, path, js=False, test="", diagnostics=None, controls=None):
    hits = defaultdict(set)
    newlines = [i.start() for i in re.finditer("\n",clean)]
    events = JS_CALL if js else CALL
    def at(pos):
        return bisect_right(newlines,pos)+1
    def note(row,num):
        if row is not None:
            hits[num].add(row.id)
    for m in events.finditer(code):
        api = m[1].lower()
        before = code[code.rfind("\n",0,m.start())+1:m.start()].rstrip()
        if not js and (before.endswith("/") or re.match(r"\s*#define\s*$",before) or before.endswith(".") and api != "send_link"):
            continue
        # run(), link() and output() are common game method names as well.
        if not js and api in {"run","link","output","ftp","browse","browse_rsc"} and not re.search(r"(?:<<|\bDIRECT_OUTPUT\([^\n]*,)\s*$",code[max(0,m.start()-400):m.start()],re.I):
            continue
        num = at(m.start())
        origin = ("game/" if not test else "")+f"{path}:{num}"
        args = arguments(clean,code,m.end())
        if args is None:
            if diagnostics is not None:
                diagnostics.append(origin+" (unbalanced call)")
            continue
        if api == "command":
            cmd = re.match(r"""\s*["'`]([.\w][\w.-]*)""",args[0]) if args else None
            if cmd:
                note(command_row(catalog,cmd[1],origin,create=not test),num)
            elif diagnostics is not None:
                diagnostics.append(origin+" (computed Byond.command target)")
        # Retain the complete expression identity even when an argument is assembled elsewhere.
        shape = re.sub(r"\\\s*\n\s*|\s+"," "," | ".join(args))
        channel = "browser" if js else "dm"
        digest = hashlib.sha256(shape.encode()).hexdigest()[:20]
        key = f"call:{channel}/{api}/{digest}"
        if not test:
            row = catalog.add(key,"interface call form",f"{channel} {api}({shape[:200]})",origin,True)
            row.reason = "Specific argument form; resolving its dynamic values and end effect needs a matching exercise."
            note(row,num)
        elif key in catalog:
            note(catalog[key],num)
        if js and api != "command":
            browser_key = ref_id("/{skin}/control/browser/"+api)
            row = catalog.get(browser_key) or catalog.add("browser-api:"+api,"browser API","Byond."+api,origin,True)
            note(row,num)
        if not js:
            base = catalog.get(ref_id("/proc/"+api)) or catalog.get("game-api:"+api)
            if base:
                # DMIndex counts basic calls; only this parser counts overloaded << forms.
                if api in {"run","link","output","ftp","browse","browse_rsc"}:
                    note(base,num)
        if controls:
            candidates = set()
            if api in {"winset","winget","winexists","winshow","winclone","output"}:
                idx = 0 if js else 1
                if len(args)>idx and re.fullmatch(r"""["'][\w.;:-]+["']""",args[idx]):
                    candidates.update(v.split(":")[0].lower() for v in args[idx][1:-1].split(";"))
            for arg in args:
                candidates.update(re.findall(r"""(?:window=|["'])([\w.-]+)\.[\w-]+(?:=|["']\s*:)""",arg,re.I))
                candidates.update(re.findall(r"\bwindow=([\w.-]+)",arg,re.I))
            for name in candidates:
                if name.lower() in controls:
                    note(catalog[controls[name.lower()]],num)
        props = set()
        if api == "winset":
            prop = args[-1] if args else ""
            if js and len(args)==3:
                prop = args[1]
            props.update(re.findall(r"""(?:^|[;"'&?\s.])([\w-]+)\s*["']?\s*=(?!=)""",prop))
            # Follow literal writes to a property bag in this proc/function, including
            # list2params(winparams) and TS computed keys such as `${element}.font-size`.
            bag = re.fullmatch(r"(?:list2params\(\s*)?([A-Za-z_]\w*)(?:\s*\))?",prop)
            if bag:
                scope = clean[:m.start()]
                boundary = r"(?m)^(?:export\s+)?(?:async\s+)?function\b" if js else r"(?m)^/\w"
                begin = max((b.start() for b in re.finditer(boundary,scope)),default=0)
                assigned = re.compile(rf"""\b{re.escape(bag[1])}\[\s*["'`]([^\n"`']+)["'`]\s*\]\s*=\s*([^\n]+)""")
                for binding in assigned.finditer(scope,begin):
                    prop_name = binding[1].rsplit(".",1)[-1]
                    if re.fullmatch(r"[\w-]+",prop_name):
                        props.add(prop_name)
                        if prop_name.startswith("on-") or prop_name=="command":
                            callback = re.match(r"""["']([.\w][\w.-]*)""",binding[2])
                            if callback:
                                note(command_row(catalog,callback[1],origin,create=not test),num)
            if js:
                props.update(re.findall(r"""(?:[{,]\s*)(?:['"](?:[\w-]+\.)*([\w-]+)['"]|([\w-]+))\s*:""",prop))
                if len(args)==3 and re.fullmatch(r"""['"][\w-]+['"]""",prop):
                    props.add(prop[1:-1])
        if api == "winget" and len(args) >= (2 if js else 3):
            prop = args[-1].strip('"\'')
            props.update(key.rsplit(".",1)[-1] for key in prop.split(";") if re.fullmatch(r"[\w.-]+",key) and args[-1][0] in "\"'")
        for key in props:
            if isinstance(key,tuple):
                key = key[0] or key[1]
            if key and (not test or ref_id("/{skin}/param/"+key) in catalog or "skin-param:"+key in catalog):
                note(skin_param(catalog,key,origin),num)
    for m in COMMAND.finditer(clean):
        # Only command assignments in a DM/browser literal, including byond://winset links.
        if code[m.start():m.start()+7].strip():
            continue
        note(command_row(catalog,m[1],("game/" if not test else "")+f"{path}:{at(m.start())}",create=not test),at(m.start()))
    if js:
        for m in re.finditer(r"""\bkey(?:Up|Down)Verb:\s*['"]([\w.-]+)""",clean):
            note(command_row(catalog,m[1],f"game/{path}:{at(m.start())}",create=not test),at(m.start()))
    for m in re.finditer(r"""\bon-(?:close|show|hide|focus|blur|size|change|status|tab)\s*=\s*(?:\\?["'])?([.\w][\w.-]*)""", clean,re.I):
        if not code[m.start():m.start()+3].strip():
            note(command_row(catalog,m[1],("game/" if not test else "")+f"{path}:{at(m.start())}",create=not test),at(m.start()))
    for num,keys in sorted(hits.items()):
        for key in keys:
            if test:
                catalog[key].test(path,num,test)
            else:
                catalog[key].use(path,num,{"use"})
