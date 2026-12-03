"""Static DM use sites. Keep unresolved receivers out of owner-specific counts."""

from collections import defaultdict
from functools import lru_cache
import re
from urllib.parse import unquote

from catalog import MOUSE, STATEMENTS, ref_id

WORD = r"[A-Za-z_]\w*"
PATH = rf"{WORD}(?:/{WORD})*"
DECL = re.compile(rf"(?<!\w)var/({PATH})", re.I)
HEADER = re.compile(rf"^(/?{PATH})(?=\s*\(|\s*$|\s*=)")
TYPED = re.compile(rf"(?<![\w/])((?:var/)?{WORD}(?:/{WORD})+)")
TOKENS = re.compile(rf"{WORD}|\?\.|\?:|<<=|>>=|\*\*=|&&=|\|\|=|%%=|~!=|~!|<=>|\+\+|--|<<|>>|&&|\|\||\*\*|%%|[=<>!~:+*/%&|^-]=|<>|::|[^\s]")
WRITES = set("= := += -= *= /= %= **= %%= <<= >>= &= |= ^= &&= ||= ++ --".split())
ROOTS = set("datum atom mob obj area turf world client list alist matrix image mutable_appearance regex database vector pixloc sound savefile icon exception".split())
PREFIX = {"obj":"atom/movable", "mob":"atom/movable", "area":"atom", "turf":"atom", "atom/movable":"atom", "atom":"datum", "image":"datum", "mutable_appearance":"image", "alist":"list", "database/query":"database"}
MODIFIERS = set("tmp static const global final private protected SpacemanDMM_should_not_sleep".lower().split())
SPECIAL = re.compile(r'''/\*|//|\{"|"|' ''', re.X)
STRING = re.compile(r'''\\.|\[|"''', re.S)
RESOURCE = re.compile(r"\\.|'", re.S)
LONG = re.compile(r'\\.|\[|"\}', re.S)
INTERPOLATION = re.compile(r'''/\*|//|\{"|"|'|\[|\]''')
BLOCK = re.compile(r"/\*|\*/")
NON_NEWLINE = re.compile(r"[^\n]+")


def blank(text):
    return NON_NEWLINE.sub(lambda m: " " * len(m[0]), text)


def views(text):
    """Two position-preserving views: literal arguments and executable expressions."""
    clean, code = [], []
    states = ["code"]
    i = 0
    while i < len(text):
        state = states[-1]
        rx = {"code":SPECIAL,"interp":INTERPOLATION,"comment":BLOCK,"string":STRING,"resource":RESOURCE,"long":LONG}[state]
        match = rx.search(text, i)
        end = match.end() if match else len(text)
        chunk = text[i:end]
        token = match[0] if match else ""
        if state == "comment":
            clean.append(blank(chunk))
            code.append(blank(chunk))
            if token == "*/":
                states.pop()
            elif token:
                states.append("comment")
        elif state in ("code", "interp"):
            start = match.start() if match else end
            clean.append(text[i:start])
            code.append(text[i:start])
            if token == "//":
                end = text.find("\n", end)
                if end == -1:
                    end = len(text)
                clean.append(blank(text[start:end]))
                code.append(blank(text[start:end]))
            elif token == "/*":
                states.append("comment")
                clean.append("  ")
                code.append("  ")
            elif token == "[" and state == "interp":
                states.append("interp")
                clean.append(token)
                code.append(token)
            elif token == "]":
                states.pop()
                clean.append(token)
                code.append(" " if states[-1] in ("string","long") else token)
            elif token:
                states.append({'"':"string","'":"resource",'{"':"long"}[token])
                clean.append(token)
                code.append(" " * len(token))
        else:
            clean.append(chunk)
            code.append(blank(chunk))
            if token == "[":
                states.append("interp")
            elif token in ('"', "'", '"}'):
                states.pop()
        i = end
    return "".join(clean), "".join(code)


def read(path):
    return path.read_text(encoding="utf-8-sig", errors="replace")


def include_tree(game):
    pending = ["tgstation.dme"]
    paths, missing = set(), set()
    while pending:
        path = pending.pop()
        if path in paths:
            continue
        paths.add(path)
        file = game / path
        if not file.exists():
            missing.add(path)
            continue
        for inc in re.findall(r'(?im)^\s*#include\s+"([^"]+\.dme?)"', read(file)):
            child = (file.parent / inc.replace("\\", "/")).resolve()
            if child.is_relative_to(game):
                pending.append(child.relative_to(game).as_posix())
    return sorted(paths - missing), sorted(missing)


def ancestors(owner):
    while owner:
        yield owner
        if owner in PREFIX:
            owner = PREFIX[owner]
        elif "/" in owner:
            owner = owner.rsplit("/", 1)[0]
        else:
            break


def declaration(parts):
    parts = [p for p in parts.lower().split("/") if p not in MODIFIERS and p != "var"]
    return (parts[-1], "/".join(parts[:-1])) if parts else ("", "")


def contexts(code):
    """Identify top-level type/proc blocks and simple indented definitions."""
    owner = base = proc = ""
    for num, line in enumerate(code.split("\n"), 1):
        header = False
        if line and line[0] not in " \t#":
            m = HEADER.match(line)
            if m:
                path = m[1].strip("/").lower()
                base = owner = path
                proc = ""
                if line[m.end():].lstrip().startswith("("):
                    owner, _, proc = path.rpartition("/")
                    owner = re.sub(r"(?:^|/)(?:proc|verb)$","",owner)
                    base = owner
                elif "/var/" in path:
                    base = owner = path.split("/var/")[0]
                header = True
        elif base and re.match(r"^(?:\t| {4})(?!\s)", line):
            m = re.match(rf"\s*(?:proc|verb)/({WORD})\s*\(", line)
            if m:
                owner, proc, header = base, m[1].lower(), True
        yield num, line, owner, proc, header


class DMIndex:
    def __init__(self, catalog):
        self.cat = catalog
        self.members = defaultdict(dict)
        self.global_procs = {}
        self.operators = {}
        self.fields = defaultdict(dict)
        self.click_keys = {}
        self.directives = {}
        self.words = {}
        for key, row in catalog.items():
            p = row.label.lower().split("/")
            leaf = p[-1]
            if row.category in ("global proc","statement") and re.fullmatch(WORD, leaf):
                self.global_procs[leaf] = key
            elif (row.category.endswith((" var"," proc")) and len(p) >= 4):
                self.members["/".join(p[1:-2])][leaf] = key
            if row.category == "operator":
                symbol = unquote(key[len("ref:/operator/"):])
                if symbol in ("<<",">>","/","/=") or ("/" not in symbol and symbol != "path"):
                    self.operators[symbol] = key
            if key.startswith("ref:/dm/preprocessor/") and len(p)==4:
                self.directives[leaf] = key
            if key.startswith("ref:/proc/var/") and leaf in ("usr","src","args","callee","global"):
                self.words[leaf] = key
        self.compiler_symbols = {name:key for name,key in self.directives.items() if name.startswith("__") or name in {"dm_version","dm_build"}}
        # Server-side wrappers are also contract entry points in some games.
        self.global_procs["send_link"] = catalog.add("game-api:send_link","client output helper","send_link","contract:send_link",True).id

    def collect_fields(self, text, path, game=True):
        # Harvest declarations even from files whose corresponding procs live elsewhere.
        for num, line, owner, proc, header in contexts(text):
            if proc or not owner:
                continue
            m = DECL.search(line)
            if not m or not re.match(r"(?:/[\w/]+/)?var/", line.strip(), re.I):
                continue
            name, ty = declaration(m[1])
            self.fields[owner][name] = ty
            if game and owner == "client" and name not in self.members[owner]:
                row = self.cat.add("game:/client/var/" + name, "game-defined client var", "/client/var/"+name, f"game/{path}:{num}")
                row.reason = "Game-declared DM storage; no dedicated native feature is required."
                self.members[owner][name] = row.id

    def scan(self, code, path, test="", track_decls=None,clean=""):
        locals_ = {}
        literal_lines = clean.split("\n")
        for num, line, owner, proc, header in contexts(code):
            if not line.strip():
                continue
            if header:
                locals_ = {}
            hits = defaultdict(set)
            def hit(key, mode="use"):
                if key:
                    hits[key].add(mode)
            member,field = self.member,self.field
            if "set " in line:
                setting = re.match(r"\s*set\s+(\w+)\s*(?:=|in\b)",line,re.I)
                if setting:
                    name = setting[1].lower()
                    for prefix in ("ref:/verb/set/","ref:/proc/set/"):
                        if prefix+name in self.cat:
                            hit(prefix+name)
            if "var/" in line:
                for modifier in re.findall(r"\bvar/(const|tmp|global|final)(?:/|\s)",line):
                    hit("ref:/var/"+modifier)
            directive = re.match(r"\s*#\s*(\w+)",line)
            if directive:
                hit(self.directives.get(directive[1].lower()))
                for symbol in re.findall(WORD,line.lower()):
                    hit(self.compiler_symbols.get(symbol))
                pragma = re.match(r"\s*#pragma\s+(\w+)",line)
                if pragma and "ref:/dm/preprocessor/pragma/"+pragma[1] in self.cat:
                    hit("ref:/dm/preprocessor/pragma/"+pragma[1])
            # Macro bodies are source uses, but the function-like macro's name is a declaration.
            if directive and directive[1] != "define":
                self.record(hits,path,num,test)
                continue
            if header and proc:
                key = member(owner,proc)
                if key and self.cat[key].category.endswith(" proc"):
                    hit(key,"override")
                if track_decls is not None:
                    track_decls.setdefault((owner+"/"+proc).lower(), f"game/{path}:{num}")
            if "vars" in line and num<=len(literal_lines):
                for access in re.finditer(r'\b(?:(\w+)(?:\?\.|\.))?vars\s*\[\s*"(\w+)"\s*\]\s*(\+\+|--|[+*/%|&^-]?=(?!=))?',literal_lines[num-1],re.I):
                    if not line[access.start():access.start()+4].strip():
                        continue
                    receiver,key,op=access.groups()
                    ty={"world":"world","client":"client","usr":"mob","src":owner,None:owner}.get(receiver,locals_.get(receiver,field(owner,receiver)))
                    target=member(ty,key.lower())
                    if target and self.cat[target].category.endswith(" var"):
                        if op!="=":
                            hit(target,"r")
                        if op:
                            hit(target,"w")
            if header and proc or "var/" in line.lower() or " as " in line:
                for m in TYPED.finditer(line):
                    if header and m.start() < line.find("("):
                        continue
                    if not m[1].startswith("var/") and not header:
                        continue
                    name, ty = declaration(m[1])
                    if not ty or ty.split("/")[0] in ROOTS:
                        locals_[name] = ty
            toks = [t.lower() for t in TOKENS.findall(line)]
            # Skip the declaration path, preserving the RHS/type-level defaults and arguments.
            start = 0
            if header:
                start = next((i+1 for i,t in enumerate(toks) if t in ("(","=")),len(toks))
            elif directive:
                start = 3
            receiver = ""
            for i in range(start,len(toks)):
                t = toks[i]
                prev = toks[i-1] if i else ""
                nxt = toks[i+1] if i+1 < len(toks) else ""
                if t in (".","?.",":","?:"):
                    if t in (".","?.","?:"):
                        hit(self.operators.get(t))
                    continue
                if t in self.operators and t not in ("/",":",".","()","[]","?[]") and not (header and t == "="):
                    hit(self.operators[t])
                if t=="[" and prev=="?":
                    hit(self.operators.get("?[]"))
                elif t=="[" and prev and (prev[-1].isalnum() or prev in ("]",")","_")):
                    hit(self.operators.get("[]"))
                if t=="/" and re.search(r"\s/\s",line):
                    hit(self.operators.get("/"))
                if t=="<<" and nxt in ("ftp","run","sound","browse","browse_rsc","output","link","image"):
                    hit("ref:/operator/%3c%3c/output")
                if t in ("<<",">>") and receiver=="savefile":
                    hit("ref:/savefile/operator/"+("%3c%3c" if t=="<<" else "%3e%3e"))
                if t in self.compiler_symbols:
                    hit(self.compiler_symbols[t])
                if t=="null":
                    hit("ref:/dm/null")
                if not t[0].isalpha() and t[0]!="_":
                    receiver = ""
                    continue
                qualified = prev in (".","?.",":","?:")
                key = None
                if qualified:
                    key = member(receiver,t)
                    receiver = {"client":"client","mob":"mob","eye":"atom","loc":"atom","contents":"list","screen":"list","images":"list","vars":"list"}.get(t,field(receiver,t))
                else:
                    receiver = ""
                    if prev == "/" and (i < 2 or toks[i-2] in ROOTS or toks[i-2] == "var" or "/" in toks[max(0,i-6):i-1]):
                        continue
                    if nxt == "(" and t in {"run","output","link","ftp","browse","browse_rsc"}:
                        continue  # interface scanner requires the target << form
                    if nxt == "(" and t in self.global_procs:
                        key = self.global_procs[t]
                    elif t in STATEMENTS:
                        key = self.global_procs.get(t)
                    elif t in self.words:
                        key = self.words[t]
                    elif t not in locals_ and (proc or nxt in WRITES):
                        key = member(owner,t)
                    receiver = {"world":"world","client":"client","usr":"mob","src":owner}.get(t,locals_.get(t,field(owner,t)))
                if key:
                    cat = self.cat[key].category
                    if cat.endswith(" var"):
                        op = nxt if nxt in WRITES else prev if prev in ("++","--") else ""
                        # Mutating list members through their standard procs changes the var's contents.
                        if nxt in (".","?.") and toks[i+2:i+4] and toks[i+2] in {"add","remove","removeall","cut","splice","insert","swap"} and self.cat[key].label.lower().endswith(("/screen","/images","/overlays","/underlays","/vis_contents","/verbs","/contents")):
                            op = "+="
                        if not proc and op and not qualified:
                            hit(key,"d")
                        else:
                            if op != "=":
                                hit(key,"r")
                            if op:
                                hit(key,"w")
                    elif not cat.endswith(" proc") or nxt == "(" or t in STATEMENTS:
                        hit(key)
                if t in self.click_keys and ((prev == "[" and nxt == "]") or (prev=="," and nxt==")" and "lazyaccess" in toks[:i])):
                    hit(self.click_keys[t])
            self.record(hits,path,num,test)

    @lru_cache(maxsize=200000)
    def member(self,ty,name):
        if ty and name in self.member_names:
            return next((self.members[o][name] for o in ancestors(ty) if name in self.members[o]),None)

    @lru_cache(maxsize=200000)
    def field(self,ty,name):
        if ty and name in self.field_names:
            for o in ancestors(ty):
                if name in self.fields[o]:
                    return self.fields[o][name]
        return ""

    def prepare(self):
        self.member_names = {name for members in self.members.values() for name in members}
        self.field_names = {name for members in self.fields.values() for name in members}

    def record(self,hits,path,num,test):
        for key,modes in hits.items():
            row = self.cat[key]
            if test:
                row.test(path,num,test)
            else:
                row.use(path,num,modes)
